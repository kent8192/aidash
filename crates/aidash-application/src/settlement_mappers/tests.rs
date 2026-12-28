use super::*;
use crate::ports::capabilities::execution_pod::RunnerRefusal;
use aidash_domain::ForbiddenReason;
use aidash_domain::settlement::RetryClass;
use std::collections::BTreeSet;

/// One source error per origin. Two origins that read alike would let a person
/// retry the wrong thing.
#[test]
fn every_origin_keeps_its_own_code() {
	let upstream = |service| Error::upstream(service, "call", "refused");
	let runner = |code| {
		Error::Runner(Box::new(RunnerRefusal {
			code,
			message: "refused".into(),
			call: None,
		}))
	};
	let cases = [
		(
			runner(ExecutionPodErrorCode::ScratchDiskFull),
			"runner.disk_full",
			RetryClass::RequiresHuman,
		),
		(
			runner(ExecutionPodErrorCode::Unknown("vendor/NEW_ERR".into())),
			"runner.unknown_protocol",
			RetryClass::RequiresHuman,
		),
		(
			Error::Conflict("changed".into()),
			"application.conflict",
			RetryClass::SameGoalEligible,
		),
		(
			Error::Invalid("bad".into()),
			"application.invalid_request",
			RetryClass::RequiresGoalOrPlanChange,
		),
		(
			Error::NotFound("task".into()),
			"application.not_found",
			RetryClass::RequiresGoalOrPlanChange,
		),
		(
			Error::from(serde_json::from_str::<u8>("x").unwrap_err()),
			"application.malformed_data",
			RetryClass::RequiresHuman,
		),
		(
			Error::QueueLimit,
			"application.queue_limit",
			RetryClass::SameGoalEligible,
		),
		(
			Error::Internal("poisoned".into()),
			"application.internal",
			RetryClass::RequiresHuman,
		),
		(
			upstream(Service::Oidc),
			"identity.sign_in_unavailable",
			RetryClass::SameGoalEligible,
		),
		(
			upstream(Service::SecretStore),
			"identity.credential_store_unavailable",
			RetryClass::SameGoalEligible,
		),
		(
			upstream(Service::ModelProvider),
			"provider.service_unavailable",
			RetryClass::SameGoalEligible,
		),
		(
			Error::RunLockContended,
			"database.lock_timeout",
			RetryClass::SameGoalEligible,
		),
		(
			Error::StaleTaskPodRead,
			"placement.stale_generation",
			RetryClass::SameGoalEligible,
		),
		(
			Error::ForbiddenBecause(ForbiddenReason::PolicyDenied),
			"authority.denied",
			RetryClass::RequiresHuman,
		),
	];
	let mut codes = BTreeSet::new();
	for (error, code, retry) in cases {
		let failure = map_application_error(&error);
		assert_eq!(failure.public_code(), code, "source={error:?}");
		assert_eq!(failure.retry_class(), retry, "source={error:?}");
		assert!(codes.insert(code), "duplicate {code}");
	}
}
