use super::*;
use aidash_application::route_refusal::{RouteReason, RouteRefusal};
use serde_json::Value;

#[test]
fn transient_provider_statuses_keep_the_worker_retry_path() {
	for (statuses, retryable) in [([408, 429, 500, 503], true), ([400, 401, 403, 413], false)] {
		for status in statuses {
			let error = NativeError::ProviderRejected {
				status,
				reason: "upstream rejected the request".into(),
			};
			assert_eq!(classify_failure(&error).retryable(), retryable, "{status}");
		}
	}
	let expired = NativeError::Invalid(
		"Credential Broker rejected Capability Token (capability_expired)".into(),
	);
	assert!(!classify_failure(&expired).retryable());
}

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

/// Root completion can fail outside a tool response. Only the structured
/// response has a place for the Node's quote (ADR 0258).
#[test]
fn root_completion_refusals_stand_alone_without_disclosing_the_quote() {
	use aidash_domain::coordination::plan::PlanRefusal;
	use aidash_domain::drive::refusal::DriveRefusal;

	let missing = "Task reader requires result.txt in Node Drive.";
	let archive = "No retained copy of result.txt; the job state is pending.";
	for (refusal, code, detail, expected) in [
		(
			DriveRefusal::ByproductMissing {
				detail: missing.into(),
			}
			.into(),
			"drive_byproduct_missing",
			missing,
			"A required file in the Root Task's byproducts folder is missing or was not published by a Participant of the Task that requires it.",
		),
		(
			DriveRefusal::ExchangeNotArchived {
				job: Uuid::nil(),
				detail: archive.into(),
			}
			.into(),
			"drive_exchange_not_archived",
			archive,
			"The file exchange Drive archive 00000000-0000-0000-0000-000000000000 has no retained copy of an exchanged file.",
		),
		(
			PlanRefusal::TaskStillActive {
				words: "reader".into(),
			}
			.refused(),
			"plan_task_still_active",
			"reader",
			"A Task in the committed plan is still active.",
		),
		(
			PlanRefusal::ObservationOwed {
				words: "reader".into(),
			}
			.refused(),
			"plan_task_owes_observation",
			"reader",
			"The Topology waits for an event of the Duty quoted here, and none has come.",
		),
	] {
		let result = serde_json::to_value(refusal.nothing_ran()).unwrap();
		assert_eq!(result["error"]["code"], code);
		assert_eq!(result["error"]["same_call"], "may_succeed");
		assert_eq!(result["error"]["quotes"][0]["author"]["kind"], "node");
		assert_eq!(result["error"]["quotes"][0]["text"], detail);

		let error = NativeError::from(Error::ToolRefused(refusal));
		assert_eq!(classify_failure(&error).message(), expected);
		let response = error.http_response();
		assert_eq!(response.status.as_u16(), 400);
		let body: Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(body["code"], code);
		assert_eq!(body["error"], expected);
		assert!(!body.to_string().contains(detail));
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
