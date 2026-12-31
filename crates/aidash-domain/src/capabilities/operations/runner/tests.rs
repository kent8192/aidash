use super::*;
use rstest::{fixture, rstest};
use serde_json::json;
#[fixture]
fn profile() -> HealthProfile {
	HealthProfile {
		image: "pinned-image".into(),
		runtime_class: "runsc".into(),
		cpu: 2,
		memory_bytes: 100,
		processes: 20,
		working_bytes: 4097,
		temporary_bytes: 300,
	}
}
#[fixture]
fn health() -> Value {
	json!({"protocol":"aidash-runner/1","verified":true,"python_verified":true,"image":"pinned-image","runtime_class":"runsc","probe":{"physical_page_size":4096,"resources":{"cpu":2,"memory_bytes":100,"swap_bytes":0,"processes":20,"working_bytes":8192,"temporary_bytes":300}}})
}
#[rstest]
fn matching_page_rounded_probes_allow_shell_and_python(profile: HealthProfile, health: Value) {
	assert!(profile.matches(&health, false));
	assert!(profile.matches(&health, true));
}
#[rstest]
#[case::protocol("/protocol",json!("other"))]
#[case::verification("/verified",json!(false))]
#[case::image("/image",json!("other"))]
#[case::runtime("/runtime_class",json!("other"))]
#[case::cpu("/probe/resources/cpu",json!(3))]
#[case::memory("/probe/resources/memory_bytes",json!(101))]
#[case::swap("/probe/resources/swap_bytes",json!(1))]
#[case::processes("/probe/resources/processes",json!(21))]
#[case::working("/probe/resources/working_bytes",json!(4097))]
#[case::temporary("/probe/resources/temporary_bytes",json!(301))]
fn an_unmatching_deployment_never_gains_execution_authority(
	profile: HealthProfile,
	mut health: Value,
	#[case] pointer: &str,
	#[case] value: Value,
) {
	*health.pointer_mut(pointer).unwrap() = value;
	assert!(!profile.matches(&health, false));
}
#[rstest]
fn python_probe_is_required_only_for_python_operations(profile: HealthProfile, mut health: Value) {
	health["python_verified"] = json!(false);
	assert!(profile.matches(&health, false));
	assert!(!profile.matches(&health, true));
}
#[rstest]
#[case::missing(Value::Null)]
#[case::zero(json!(0))]
fn unreported_page_size_keeps_the_original_exact_byte_fallback(
	profile: HealthProfile,
	mut health: Value,
	#[case] page: Value,
) {
	health["probe"]["physical_page_size"] = page;
	health["probe"]["resources"]["working_bytes"] = json!(4097);
	assert!(profile.matches(&health, false));
}
#[rstest]
#[case::round_up(4097, 4096, Some(8192))]
#[case::minimum(0, 4096, Some(4096))]
#[case::no_page(4097, 0, None)]
#[case::overflow(u64::MAX, 4096, None)]
fn physical_page_rounding_is_checked_and_preserves_the_minimum_page(
	#[case] bytes: u64,
	#[case] page: u64,
	#[case] expected: Option<u64>,
) {
	assert_eq!(rounded_working_bytes(bytes, page), expected);
}

#[rstest::rstest]
#[case("stopped", Some("cancelled"), true, ExchangeOutcome::Cancelled)]
#[case(
	"failed",
	Some("cancelled_before_prompt"),
	false,
	ExchangeOutcome::Cancelled
)]
// Once the prompt was queued, "before the prompt" cannot be true.
#[case(
	"failed",
	Some("cancelled_before_prompt"),
	true,
	ExchangeOutcome::Uncertain
)]
#[case("stopped", None, true, ExchangeOutcome::Completed)]
#[case(
	"failed",
	Some("authentication_required"),
	false,
	ExchangeOutcome::AuthenticationRequired
)]
#[case(
	"failed",
	Some("allowance_exhausted"),
	true,
	ExchangeOutcome::AllowanceExhausted
)]
#[case("failed", Some("rate_limited"), true, ExchangeOutcome::RateLimited)]
#[case(
	"failed",
	Some("api_key_rejected"),
	true,
	ExchangeOutcome::ApiKeyRejected
)]
#[case("failed", Some("crashed"), true, ExchangeOutcome::Uncertain)]
#[case("failed", Some("crashed"), false, ExchangeOutcome::Failed)]
#[case("unknown", None, true, ExchangeOutcome::Failed)]
fn a_reply_is_read_together_with_whether_the_prompt_was_queued(
	#[case] status: &str,
	#[case] reason: Option<&str>,
	#[case] queued: bool,
	#[case] outcome: ExchangeOutcome,
) {
	assert_eq!(ExchangeOutcome::from_reply(status, reason, queued), outcome);
}

#[test]
fn a_refused_prompt_is_uncertain_only_when_it_was_queued() {
	use super::super::OperationState as S;
	use ExchangeOutcome as E;
	for refused in [
		E::AuthenticationRequired,
		E::AllowanceExhausted,
		E::RateLimited,
		E::ApiKeyRejected,
	] {
		assert!(refused.possible_effects(true), "{refused:?}");
		assert!(!refused.possible_effects(false), "{refused:?}");
		assert_eq!(refused.report(false, false, true), S::Uncertain);
		assert_eq!(refused.report(false, false, false), S::Failed);
	}
	assert!(E::Uncertain.possible_effects(false));
	for settled in [E::Cancelled, E::Completed, E::Failed] {
		assert!(!settled.possible_effects(true), "{settled:?}");
	}
	assert_eq!(E::Cancelled.report(true, true, true), S::Cancelled);
	assert_eq!(E::Completed.report(true, true, true), S::Completed);
	assert_eq!(E::Failed.report(true, true, true), S::Failed);
	// Only signing in and reading the history keep the operation running.
	assert_eq!(
		E::AuthenticationRequired.report(true, false, true),
		S::Running
	);
	assert_eq!(E::RateLimited.report(true, true, true), S::Uncertain);
	assert_eq!(E::Uncertain.report(false, true, true), S::Running);
	assert_eq!(E::Uncertain.report(true, false, true), S::Uncertain);
}

#[test]
fn a_stop_receipt_claims_no_more_than_the_journal_proves() {
	use super::super::OperationState as S;
	for (dispatch, fact, receipt) in [
		(
			DispatchFact::FencedBeforeSend,
			JobFact::Cancelled,
			(S::Cancelled, true, false),
		),
		(
			DispatchFact::InterruptedBeforeSend,
			JobFact::Failed,
			(S::Failed, true, false),
		),
		(
			DispatchFact::LostReply,
			JobFact::Uncertain,
			(S::Uncertain, true, true),
		),
		// A reply arrived, so a stop cannot say that nothing happened.
		(
			DispatchFact::ReceivedReply,
			JobFact::Completed,
			(S::Uncertain, true, true),
		),
	] {
		assert_eq!(dispatch.observation(), fact);
		assert_eq!(fact.stop_receipt(false), receipt, "{fact:?}");
		assert_eq!(fact.stop_receipt(true), (S::Uncertain, false, true));
	}
	for unsettled in [
		JobFact::AwaitingFiles,
		JobFact::Accepted,
		JobFact::Starting,
		JobFact::Dispatching,
		JobFact::Retiring,
		JobFact::Absent,
	] {
		assert!(!unsettled.settled());
		assert_eq!(unsettled.stop_receipt(false), (S::Uncertain, false, true));
	}
}
