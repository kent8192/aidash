use super::Error;
use crate::database::fixture::PoolFixture as _;
use aidash_application::ports::tools::ListFailure;
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use rstest::{fixture, rstest};
use serde_json::Value;

// Keep the native error below Clippy's large-error threshold.
const _: () = assert!(std::mem::size_of::<Error>() < 128);

#[test]
fn dependency_wait_keeps_its_recovery_data_and_http_contract_across_ports() {
	use aidash_application::{
		Error as ApplicationError,
		recovery::{DependencyWait, ExecutionFailure, ProviderAdmissionWait},
	};
	let started_at = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
	let wait = DependencyWait {
		service: "test-service".into(),
		reason: "test-outage".into(),
		asked: Some("test-operator".into()),
		outage_id: Some("test-id".into()),
		probes: true,
		started_at,
		next_try: started_at + chrono::Duration::seconds(30),
	};
	let assert_wait = |actual: &DependencyWait| {
		assert_eq!(actual.service, wait.service);
		assert_eq!(actual.reason, wait.reason);
		assert_eq!(actual.asked, wait.asked);
		assert_eq!(actual.outage_id, wait.outage_id);
		assert_eq!(actual.probes, wait.probes);
		assert_eq!(actual.started_at, wait.started_at);
		assert_eq!(actual.next_try, wait.next_try);
	};
	for application in [
		ApplicationError::Port(Box::new(wait.clone())),
		ApplicationError::Port(Box::new(ProviderAdmissionWait(wait.clone()))),
	] {
		let native = Error::from(application);
		let Error::DependencyWait(actual) = &native else {
			panic!("lost dependency wait: {native}");
		};
		assert_wait(actual);
		let failure = crate::apps::execution::repositories::worker::classify_failure(&native);
		let ExecutionFailure::DependencyWait(actual) = failure else {
			panic!("lost dependency wait classification");
		};
		assert_wait(&actual);
		let ApplicationError::Port(port) = ApplicationError::from(native) else {
			panic!("lost dependency wait port");
		};
		assert_wait(
			port.downcast_ref::<DependencyWait>()
				.expect("typed dependency wait"),
		);
		let response = Error::from(ApplicationError::Port(port)).http_response();
		assert_eq!(response.status.as_u16(), 503);
		assert_eq!(response.headers["retry-after"], "1");
		let body: Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(body["error"], wait.to_string());
	}
}

#[test]
fn credential_refusals_keep_status_and_report_the_reason() {
	use crate::error::CredentialReason;
	for (error, status, reason) in [
		(
			Error::CredentialUnauthorized(CredentialReason::Expired),
			401,
			"expired",
		),
		(
			Error::CredentialUnauthorized(CredentialReason::Revoked),
			401,
			"revoked",
		),
		(
			Error::CredentialUnauthorized(CredentialReason::ParentEnded),
			401,
			"parent_ended",
		),
		(
			Error::CredentialForbidden(CredentialReason::MappingDisabled),
			403,
			"mapping_disabled",
		),
		(
			Error::from(aidash_application::Error::IdentityDisabled),
			403,
			"identity_disabled",
		),
		(
			Error::AccountSuspended { epoch: 1 },
			403,
			"account_suspended",
		),
	] {
		let response = error.http_response();
		assert_eq!(response.status.as_u16(), status);
		let body: Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(body["reason"], reason);
	}
}

#[test]
fn a_refusal_reads_the_same_whatever_its_reason() {
	use aidash_application::Error as ApplicationError;
	use aidash_domain::{Error as DomainError, ForbiddenReason};
	let reason = ForbiddenReason::PolicyDenied;
	let lifted = ApplicationError::from(DomainError::ForbiddenBecause(reason));
	assert!(matches!(lifted, ApplicationError::ForbiddenBecause(_)));
	let plain = Error::ForbiddenBecause(ForbiddenReason::NotVisible);
	assert!(plain.is_forbidden());
	assert_eq!(plain.forbidden_reason(), Some(ForbiddenReason::NotVisible));
	let message = plain.to_string();
	let plain = plain.http_response();
	assert_eq!(plain.status.as_u16(), 403);
	for error in [
		Error::from(lifted),
		Error::from(DomainError::ForbiddenBecause(reason)),
		Error::from(ApplicationError::from(Error::ForbiddenBecause(reason))),
	] {
		assert!(error.is_forbidden());
		assert_eq!(error.forbidden_reason(), Some(reason));
		assert_eq!(error.to_string(), message);
		let response = error.http_response();
		assert_eq!(response.status, plain.status);
		assert_eq!(response.headers, plain.headers);
		assert_eq!(response.body, plain.body);
	}
	// A credential refusal tells its caller why, so it is a different answer.
	let credential = Error::from(ApplicationError::IdentityDisabled);
	assert!(!credential.is_forbidden());
}

#[fixture]
fn database_error() -> DatabaseError {
	DatabaseError::new(DatabaseErrorKind::Query, "private database diagnostic")
}

#[rstest]
#[case("55P03", 503, Some("x-aidash-transaction-pending"), true)]
#[case("A3301", 409, Some("x-aidash-run-message-pending"), true)]
#[case("40001", 503, None, true)]
#[case("57014", 503, None, true)]
#[case("23514", 500, None, false)]
fn native_database_errors_preserve_retry_signals_without_exposing_diagnostics(
	database_error: DatabaseError,
	#[case] code: &str,
	#[case] status: u16,
	#[case] header: Option<&str>,
	#[case] retryable: bool,
) {
	// Arrange
	let error = Error::Framework(database_error.with_code(code).into());
	assert_eq!(error.is_transient_database(), retryable);
	// Act
	let response = error.http_response();
	// Assert
	assert_eq!(response.status.as_u16(), status);
	if let Some(header) = header {
		assert_eq!(response.headers[header], "1");
	}
	assert_eq!(response.headers.contains_key("retry-after"), status == 503);
	let body: Value = serde_json::from_slice(&response.body).unwrap();
	assert!(!body.to_string().contains("private database diagnostic"));
}

#[rstest]
fn transaction_peer_distinguishes_a_refused_lock_from_an_occupied_gate(
	database_error: DatabaseError,
) {
	use crate::apps::federation::transactions::services::protocol::peer_error;

	let refusal = Error::Framework(database_error.with_code("55P03").into());
	let through_port = Error::from(aidash_application::Error::from(refusal));
	let busy = peer_error(through_port).http_response();
	assert_eq!(busy.status.as_u16(), 503);
	assert_eq!(busy.headers["retry-after"], "1");
	assert!(!busy.headers.contains_key("x-aidash-transaction-pending"));
	let body: Value = serde_json::from_slice(&busy.body).unwrap();
	assert!(!body.to_string().contains("private database diagnostic"));

	let pending = peer_error(Error::TransactionPending).http_response();
	assert_eq!(pending.status.as_u16(), 503);
	assert_eq!(pending.headers["retry-after"], "1");
	assert_eq!(pending.headers["x-aidash-transaction-pending"], "1");
}

#[rstest]
#[case("23514", "tasks_parent_cycle", 400)]
#[case("23514", "tasks_dependencies_managed", 500)]
#[case("23503", "tasks_dependency_cycle", 500)]
fn task_cycle_responses_require_both_the_sqlstate_and_constraint(
	database_error: DatabaseError,
	#[case] code: &str,
	#[case] constraint: &str,
	#[case] status: u16,
) {
	let database_error = database_error.with_code(code).with_constraint(constraint);
	let response = Error::Framework(database_error.into()).http_response();
	assert_eq!(response.status.as_u16(), status);
	assert!(!response.headers.contains_key("retry-after"));
	let body: Value = serde_json::from_slice(&response.body).unwrap();
	assert!(!body.to_string().contains("private database diagnostic"));
}

#[rstest]
#[case(crate::semantic::remote::Failure::Pending, 503, "pending")]
#[case(crate::semantic::remote::Failure::Unavailable, 503, "unavailable")]
#[case(crate::semantic::remote::Failure::IndexRepair, 503, "unavailable")]
#[case(crate::semantic::remote::Failure::Authority, 409, "authority")]
#[case(crate::semantic::remote::Failure::Stale, 409, "stale")]
#[case(
	crate::semantic::remote::Failure::DurableMemoryBudget,
	409,
	"context_budget"
)]
fn semantic_failures_preserve_status_and_retry_headers(
	#[case] reason: crate::semantic::remote::Failure,
	#[case] status: u16,
	#[case] code: &str,
) {
	let error = Error::RemoteSemantic(reason);
	let expected = error.to_string();
	let response = error.http_response();
	assert_eq!(response.status.as_u16(), status);
	assert_eq!(response.headers["x-aidash-semantic-reason"], code);
	assert_eq!(
		response
			.headers
			.get("x-aidash-semantic-cause")
			.map(|value| value.to_str().unwrap()),
		match reason {
			crate::semantic::remote::Failure::DurableMemoryBudget => Some("durable_memory_budget"),
			crate::semantic::remote::Failure::IndexRepair => Some("index_repair"),
			_ => None,
		}
	);
	assert_eq!(response.headers.contains_key("retry-after"), status == 503);
	let body: Value = serde_json::from_slice(&response.body).unwrap();
	assert_eq!(body["error"], expected);
}

#[rstest]
#[case::index(false)]
#[case::source(true)]
fn persisted_semantic_decode_errors_keep_the_internal_error_boundary(#[case] source: bool) {
	// Arrange: neither saved data failure is a client-supplied parameter failure.
	let error = if source {
		aidash_domain::semantic::indexing::source(
			&aidash_domain::semantic::indexing::IndexingEntry {
				id: uuid::Uuid::nil(),
				thread_id: uuid::Uuid::nil(),
				source: serde_json::json!({"kind":"memory","private":"saved source diagnostic"}),
				revision: 1,
				point_id: uuid::Uuid::nil(),
				state: aidash_domain::semantic::indexing::EntryState::Pending,
				attempts: 0,
			},
		)
		.unwrap_err()
	} else {
		aidash_domain::semantic::mutations::Index {
			thread_id: uuid::Uuid::nil(),
			tenant: "tenant".into(),
			revision: 1,
			spec: serde_json::json!({"private":"saved index diagnostic"}),
			collection: "collection".into(),
			updated_at: chrono::Utc::now(),
		}
		.configuration()
		.unwrap_err()
	};
	// Act: exercise the use-case error conversion and Reinhardt response together.
	let error = Error::from(aidash_application::Error::from(error));
	assert!(matches!(error, Error::Json(_)));
	let response = error.http_response();
	// Assert: the public envelope stays identical and contains no saved diagnostic.
	assert_eq!(response.status.as_u16(), 500);
	assert_eq!(
		serde_json::from_slice::<Value>(&response.body).unwrap(),
		serde_json::json!({"error":"operation failed; see server logs"})
	);
	assert!(!response.headers.contains_key("retry-after"));
}

/// #728: a temporary failure used to end the Run for good.
#[rstest]
#[case("40001")]
#[case("40P01")]
#[case("55P03")]
#[case("57014")]
#[case("57P01")]
#[case("08006")]
fn a_temporary_database_error_defers_the_run(database_error: DatabaseError, #[case] code: &str) {
	// Arrange
	let error = Error::Framework(database_error.with_code(code).into());
	// Act
	let application = aidash_application::Error::from(error);
	assert!(!application.is_placement_contention());
	let failure =
		crate::apps::execution::repositories::worker::classify_failure(&Error::from(application));
	// Assert
	assert!(matches!(
		failure,
		aidash_application::recovery::ExecutionFailure::DatabaseUnavailable
	));
}

/// Only a connection failure starts a hold on lease recoveries (ADR 0123).
#[rstest]
#[case::connection_lost(DatabaseErrorKind::Query, Some("08006"), true)]
#[case::shutting_down(DatabaseErrorKind::Query, Some("57P01"), true)]
#[case::cannot_connect_now(DatabaseErrorKind::Query, Some("57P03"), true)]
#[case::idle_session_lost(DatabaseErrorKind::Query, Some("57P05"), true)]
#[case::pool_acquire_timeout(DatabaseErrorKind::Timeout, None, false)]
#[case::refused(DatabaseErrorKind::Connection, None, true)]
#[case::connection_limit(DatabaseErrorKind::Query, Some("53300"), false)]
#[case::deadlock(DatabaseErrorKind::Query, Some("40P01"), false)]
#[case::lock_wait(DatabaseErrorKind::Query, Some("55P03"), false)]
#[case::statement_timeout(DatabaseErrorKind::Query, Some("57014"), false)]
fn only_an_unreachable_database_holds_lease_recoveries(
	#[case] kind: DatabaseErrorKind,
	#[case] code: Option<&str>,
	#[case] unreachable: bool,
) {
	// Arrange
	let mut error = DatabaseError::new(kind, "private database diagnostic");
	if let Some(code) = code {
		error = error.with_code(code);
	}
	let error = Error::Framework(error.into());
	let outage = crate::apps::execution::repositories::store::run_state::Outage::default();
	// Act
	outage.note(&error, 30);
	// Assert
	assert_eq!(error.is_database_unreachable(), unreachable);
	assert_eq!(outage.holds_recoveries(30), unreachable);
	assert!(!outage.holds_recoveries(0));
}

#[tokio::test(start_paused = true)]
async fn repeated_connection_failures_cannot_keep_holding_lease_recoveries() {
	use std::time::Duration;
	use tokio::time::advance;

	let error = Error::Framework(DatabaseError::new(DatabaseErrorKind::Connection, "lost").into());
	let outage = crate::apps::execution::repositories::store::run_state::Outage::default();
	outage.note(&error, 30);
	advance(Duration::from_secs(29)).await;
	outage.note(&error, 30);
	assert!(outage.holds_recoveries(30));

	advance(Duration::from_secs(1)).await;
	assert!(!outage.holds_recoveries(30));
	outage.note(&error, 30);
	assert!(!outage.holds_recoveries(30));

	advance(Duration::from_secs(30)).await;
	outage.note(&error, 30);
	assert!(outage.holds_recoveries(30));
}

/// #1430: a refusal in step admission names its check. One a person can lift pauses the Run; one
/// nobody can lift fails it. Neither is the bare, unnamed `Forbidden` that paused a Conductor
/// forever.
#[test]
fn step_admission_refusals_pause_or_fail_by_whether_a_person_can_lift_them() {
	use aidash_application::{
		authorization::worker_entry::{policy_refusal, unliftable_refusal},
		recovery::{AuthorityFailure, ExecutionFailure},
	};
	let classify = crate::apps::execution::repositories::worker::classify_failure;
	for check in ["run.read", "registry.read", "message read", "authorize"] {
		let failure = classify(&Error::from(policy_refusal(check)));
		assert!(
			matches!(
				&failure,
				ExecutionFailure::Authority(AuthorityFailure::Denied(Some(refusal)))
					if refusal.tool == "step admission" && refusal.action.as_deref() == Some(check)
			),
			"{check}: {failure:?}"
		);
	}
	for check in [
		"local_lease",
		"scratch_space",
		"require_node_inputs",
		"message read",
	] {
		let failure = classify(&Error::from(unliftable_refusal(check, "gone")));
		assert!(
			matches!(
				&failure,
				ExecutionFailure::Other(message)
					if message.starts_with(&format!("conflict: step admission: {check} refused"))
					|| message.contains(&format!("step admission: {check} refused"))
			),
			"{check}: {failure:?}"
		);
	}
}

#[rstest]
fn placement_contention_preserves_the_lock_source_without_signaling_an_atomic_gate(
	database_error: DatabaseError,
) {
	let space = uuid::Uuid::new_v4();
	let lock = Error::Framework(database_error.with_code("55P03").into());
	let busy = aidash_application::PlacementContention::new(space, lock);
	let error = aidash_application::Error::from(busy);
	assert!(error.is_placement_contention());
	let native = Error::from(error);
	assert!(native.is_database() && native.has_database_code("55P03"));
	let response = native.http_response();
	assert_eq!(response.status.as_u16(), 503);
	assert_eq!(response.headers["retry-after"], "1");
	assert!(
		!response
			.headers
			.contains_key("x-aidash-transaction-pending")
	);
	let body: Value = serde_json::from_slice(&response.body).unwrap();
	assert!(!body.to_string().contains("private database diagnostic"));
	assert!(!body.to_string().contains(&space.to_string()));
}

/// A step's error becomes a server error and back when its authority ends. The
/// settlement classifies what comes out, so the kind must survive the way and
/// preserve its Reinhardt HTTP response contract.
#[rstest]
#[case::provider_refusal(
	aidash_application::Error::ProviderRejected { status: 422, reason: "refused".into() },
	"provider.model_unavailable",
	422
)]
#[case::orchestration(
	aidash_application::Error::OrchestrationUnavailable,
	"runner.sandbox_unavailable",
	503
)]
#[case::oauth_client_secrets(
	aidash_application::Error::OAuthClientSecretsUnavailable,
	"identity.credential_store_unavailable",
	503
)]
fn a_failure_keeps_its_settlement_code_through_the_server_error(
	#[case] error: aidash_application::Error,
	#[case] code: &str,
	#[case] expected_status: u16,
) {
	use aidash_application::settlement_mappers::map_application_error;
	assert_eq!(map_application_error(&error).public_code(), code);

	let native = Error::from(error);
	let expected_message = native.to_string();
	let returned = aidash_application::Error::from(native);
	assert_eq!(map_application_error(&returned).public_code(), code);

	let response: reinhardt::Response = Error::from(returned).http_response();
	assert_eq!(response.status.as_u16(), expected_status);
	let body: Value = serde_json::from_slice(&response.body).unwrap();
	assert_eq!(body["error"], expected_message);
}
