use super::*;
use aidash_application::capabilities::extraction::Extracted;
use aidash_domain::capabilities::extraction::{Bookmark as Outline, Summary};
use rstest::rstest;

fn extracted(state: &str, text: bool) -> Extracted {
	Extracted {
		summary: Summary {
			state: state.into(),
			output: None,
			bytes: 0,
			page_count: Some(3),
			pages_without_text: vec![2],
			outline: None,
			skipped_pages: vec![3],
		},
		text,
		bookmarks: vec![
			Outline {
				title: "Part 1".into(),
				page: Some(1),
			},
			Outline {
				title: "Nowhere".into(),
				page: None,
			},
			Outline {
				title: "Past the end".into(),
				page: Some(9),
			},
		],
		bookmarks_omitted: None,
	}
}

#[test]
fn an_extracted_book_records_its_pages_and_the_bookmarks_that_open_a_page() {
	// Act
	let attempt = attempt(extracted("ready", true), "one\x0ctwo".into());
	// Assert: the table of contents reads pages and bookmarks from here.
	let Attempt::Extracted { text, details } = attempt else {
		panic!("{attempt:?}")
	};
	assert_eq!(text, "one\x0ctwo");
	assert_eq!(details.pages, Some(3));
	assert_eq!(details.pages_without_text, [2]);
	assert_eq!(details.skipped_pages, [3]);
	assert_eq!(
		details.bookmarks,
		[Bookmark {
			title: "Part 1".into(),
			page: 1,
			level: 0
		}]
	);
}

#[test]
fn a_scan_without_a_text_layer_is_kept_for_page_images() {
	let attempt = attempt(extracted("non_extractable", false), Vec::new());
	let Attempt::Extracted { text, details } = attempt else {
		panic!("{attempt:?}")
	};
	assert_eq!(text, "");
	assert_eq!(details.pages, Some(3));
}

#[rstest]
#[case::encrypted("encrypted")]
#[case::malformed("malformed")]
#[case::unsupported("unsupported")]
fn a_document_the_runner_cannot_open_is_unreadable_with_its_reason(#[case] state: &str) {
	assert_eq!(
		attempt(extracted(state, false), Vec::new()),
		Attempt::Unreadable(state.into())
	);
}

#[test]
fn only_a_reference_document_claim_names_an_original() {
	let original = DocumentOriginal {
		digest: "a".repeat(64),
		size: 7,
	};
	assert_eq!(claimed(&json!({ CLAIM: original })), Some(original));
	assert_eq!(
		claimed(&json!({"reference_id": Uuid::nil(), "reused": false})),
		None
	);
}

fn db_error(
	code: &str,
	kind: reinhardt::core::exception::DatabaseErrorKind,
	message: &str,
) -> Error {
	use reinhardt::core::exception::DatabaseError;
	Error::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn fast_policy() -> SettlementPolicy {
	SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 4,
			first: Duration::from_millis(5),
			cap: Duration::from_millis(15),
			budget: Duration::from_millis(120),
		},
		lock_reserve: Duration::from_millis(10),
		max_lock_timeout: Duration::from_millis(50),
	}
}

fn sample_claimed(until: chrono::DateTime<chrono::Utc>) -> Claimed {
	Claimed {
		tenant: "acme".into(),
		agent_id: "reader".into(),
		agent_version: "1.0.0".into(),
		document_index: 0,
		original: DocumentOriginal {
			digest: "a".repeat(64),
			size: 12,
		},
		media_type: "text/plain".into(),
		waits: 1,
		claimed_until: until,
	}
}

#[tokio::test]
async fn transient_db_contention_retries_settlement_without_consuming_waits() {
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	// Transient 55P03 and 40P01 recover via LeasedSettlement without falling
	// back to `storage_unavailable` or consuming business `waits`.
	let store_attempts = AtomicU32::new(0);
	let fallback_calls = AtomicU32::new(0);
	let outcome = store_settlement_with(
		AttemptState::ResponseObtainedReceiptPending,
		fast_policy(),
		|_deadline| {
			let attempt = store_attempts.fetch_add(1, Ordering::SeqCst);
			async move {
				match attempt {
					0 => Err(db_error(
						"55P03",
						DatabaseErrorKind::Timeout,
						"lock timeout",
					)),
					1 => Err(db_error(
						"40P01",
						DatabaseErrorKind::Transaction,
						"deadlock",
					)),
					_ => Ok(true),
				}
			}
		},
		|_deadline| {
			fallback_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(true) }
		},
	)
	.await
	.unwrap();
	assert!(matches!(outcome, StorageOutcome::Stored));
	assert_eq!(store_attempts.load(Ordering::SeqCst), 3);
	assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

	// Persistent 55P03 past the retry budget retains the lease and never
	// consumes `storage_unavailable` waits.
	let store_attempts = AtomicU32::new(0);
	let fallback_calls = AtomicU32::new(0);
	let outcome = store_settlement_with(
		AttemptState::ResponseObtainedReceiptPending,
		fast_policy(),
		|_deadline| {
			store_attempts.fetch_add(1, Ordering::SeqCst);
			async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) }
		},
		|_deadline| {
			fallback_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(true) }
		},
	)
	.await
	.unwrap();
	match outcome {
		StorageOutcome::DeferredRetainLease {
			error,
			outcome,
			reason,
		} => {
			assert!(error.has_database_code("55P03"));
			assert_eq!(outcome, CommitOutcome::ConfirmedRollback);
			assert_eq!(reason, RetentionReason::ResponseObtainedReceiptPending);
		}
		other => panic!("expected lease retention after 55P03 exhaustion, got {other:?}"),
	}
	assert!(store_attempts.load(Ordering::SeqCst) >= 2);
	assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

	// Lost commit reply (08007) stops immediately without retrying or
	// consuming business `waits`.
	let store_attempts = AtomicU32::new(0);
	let fallback_calls = AtomicU32::new(0);
	let outcome = store_settlement_with(
		AttemptState::ResponseObtainedReceiptPending,
		fast_policy(),
		|_deadline| {
			store_attempts.fetch_add(1, Ordering::SeqCst);
			async {
				Err(db_error(
					"08007",
					DatabaseErrorKind::Connection,
					"transaction resolution unknown",
				))
			}
		},
		|_deadline| {
			fallback_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(true) }
		},
	)
	.await
	.unwrap();
	match outcome {
		StorageOutcome::DeferredRetainLease {
			error,
			outcome,
			reason,
		} => {
			assert!(error.has_database_code("08007"));
			assert_eq!(outcome, CommitOutcome::UnknownLostReply);
			assert_eq!(reason, RetentionReason::OutcomeUnknownAfterCrash);
		}
		other => panic!("expected lease retention on 08007, got {other:?}"),
	}
	assert_eq!(store_attempts.load(Ordering::SeqCst), 1);
	assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

	// A deferred result is saved again under the same claim instead of leaving
	// the claim to lapse, which would count as a failed extraction.
	let deferred = || StorageOutcome::DeferredRetainLease {
		error: db_error("55P03", DatabaseErrorKind::Timeout, "row busy"),
		outcome: CommitOutcome::ConfirmedRollback,
		reason: RetentionReason::ResponseObtainedReceiptPending,
	};
	let mut saves = 0;
	let outcome = store_until_expiry(chrono::Utc::now() + chrono::Duration::minutes(5), || {
		saves += 1;
		let outcome = if saves == 1 {
			deferred()
		} else {
			StorageOutcome::Stored
		};
		async move { Ok(outcome) }
	})
	.await
	.unwrap();
	assert!(matches!(outcome, StorageOutcome::Stored));
	assert_eq!(saves, 2);
	// A claim about to end is not held on to.
	let outcome = store_until_expiry(chrono::Utc::now(), || async { Ok(deferred()) })
		.await
		.unwrap();
	assert!(matches!(
		outcome,
		StorageOutcome::DeferredRetainLease { .. }
	));

	// Genuine non-transient storage failure still records `storage_unavailable`.
	let store_attempts = AtomicU32::new(0);
	let fallback_calls = AtomicU32::new(0);
	let outcome = store_settlement_with(
		AttemptState::ResponseObtainedReceiptPending,
		fast_policy(),
		|_deadline| {
			store_attempts.fetch_add(1, Ordering::SeqCst);
			async { Err(Error::Invalid("storage rejected payload".into())) }
		},
		|_deadline| {
			fallback_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(true) }
		},
	)
	.await
	.unwrap();
	assert!(matches!(
		outcome,
		StorageOutcome::RecordedStorageUnavailable
	));
	assert_eq!(store_attempts.load(Ordering::SeqCst), 1);
	assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn renewal_retries_transient_contention_and_preserves_claim_token() {
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	let now = chrono::Utc::now();
	let initial_until = now + chrono::Duration::seconds(300);
	let renewed_until = now + chrono::Duration::seconds(900);

	// Fence generation tracks the claim token timestamp.
	let initial_claimed = sample_claimed(initial_until);
	let renewed_claimed = sample_claimed(renewed_until);
	let initial_fence = extraction_records::attempt_fence(&initial_claimed);
	let renewed_fence = extraction_records::attempt_fence(&renewed_claimed);
	assert_ne!(initial_fence, renewed_fence);
	assert_ne!(
		extraction_records::revocation_key(&initial_claimed),
		extraction_records::revocation_key(&renewed_claimed)
	);

	// Transient 55P03 during renewal retries and returns the committed token.
	let attempts = AtomicU32::new(0);
	let action = renew_claim_with(
		"refdoc_extract_renew",
		fast_policy(),
		initial_until,
		now,
		|_deadline| {
			let attempt = attempts.fetch_add(1, Ordering::SeqCst);
			async move {
				if attempt == 0 {
					Err(db_error(
						"55P03",
						DatabaseErrorKind::Timeout,
						"lock timeout",
					))
				} else {
					Ok(Some(renewed_until))
				}
			}
		},
	)
	.await;
	assert!(matches!(action, RenewAction::Continue(Some(until)) if until == renewed_until));
	assert_eq!(attempts.load(Ordering::SeqCst), 2);

	// Exhausted contention while the lease is still valid keeps running with
	// the existing token rather than abandoning the in-flight extraction.
	let action = renew_claim_with(
		"refdoc_extract_renew",
		fast_policy(),
		initial_until,
		now,
		|_deadline| async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) },
	)
	.await;
	assert!(matches!(action, RenewAction::Continue(None)));

	// Exhausted contention after lease expiry stops instead of extending an
	// expired claim token.
	let action = renew_claim_with(
		"refdoc_extract_renew",
		fast_policy(),
		initial_until,
		initial_until,
		|_deadline| async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) },
	)
	.await;
	assert!(matches!(action, RenewAction::StopError(error) if error.has_database_code("55P03")));

	// A missing/stolen claim token stops the worker immediately.
	let action = renew_claim_with(
		"refdoc_extract_renew",
		fast_policy(),
		initial_until,
		now,
		|_deadline| async { Ok(None) },
	)
	.await;
	assert!(matches!(action, RenewAction::StopClaimLost));
}

#[tokio::test]
async fn pre_dispatch_releases_safely_while_dispatched_retains_lease() {
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	let claimed = sample_claimed(chrono::Utc::now() + chrono::Duration::seconds(600));
	let fence = extraction_records::attempt_fence(&claimed);
	let rev_key = extraction_records::revocation_key(&claimed);

	// Never-dispatched attempt releases cleanly with a PreDispatchProof.
	let released = release_claim_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|proof, _deadline| {
			let fence = fence.clone();
			async move {
				assert!(proof.matches(&fence));
				Ok(ReleaseApplyOutcome::Released)
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(
		released,
		ReconciliationOutcome::Released {
			fence: fence.clone()
		}
	);

	// Persistent 55P03 during apply_release defers to the next sweep while
	// preserving the generation fence.
	let deferred_apply = release_claim_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|_proof, _deadline| async {
			Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy"))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		deferred_apply,
		ReconciliationOutcome::DeferredForNextSweep {
			fence: fence.clone(),
			revocation_key: rev_key.clone(),
			revoked: true,
		}
	);

	// Persistent 55P03 during atomic_revoke never forges a PreDispatchProof
	// and defers safely to the next sweep.
	let release_calls = AtomicU32::new(0);
	let deferred_revoke = release_claim_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) },
		|_proof, _deadline| {
			release_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(release_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		deferred_revoke,
		ReconciliationOutcome::DeferredForNextSweep {
			fence: fence.clone(),
			revocation_key: rev_key.clone(),
			revoked: false,
		}
	);

	// Newer generation fence mismatch prevents release.
	let mismatched = release_claim_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|_proof, _deadline| async {
			Ok(ReleaseApplyOutcome::Retained(
				RetentionReason::FenceMismatch,
			))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		mismatched,
		ReconciliationOutcome::Retained {
			fence: fence.clone(),
			reason: RetentionReason::FenceMismatch,
		}
	);

	// Authorized, outcome-unknown, and response-obtained attempts must never
	// be revoked or released as unexecuted.
	for state in [
		AttemptState::DispatchAuthorized,
		AttemptState::DispatchedOutcomeUnknown,
		AttemptState::ResponseObtainedReceiptPending,
	] {
		let revoke_calls = AtomicU32::new(0);
		let release_calls = AtomicU32::new(0);
		let outcome = release_claim_with(
			fence.clone(),
			rev_key.clone(),
			state,
			fast_policy(),
			|_deadline| {
				revoke_calls.fetch_add(1, Ordering::SeqCst);
				async { Ok(RevocationDecision::RevokedNeverDispatched) }
			},
			|_proof, _deadline| {
				release_calls.fetch_add(1, Ordering::SeqCst);
				async { Ok(ReleaseApplyOutcome::Released) }
			},
		)
		.await
		.unwrap();
		assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
		assert_eq!(release_calls.load(Ordering::SeqCst), 0);
		assert_eq!(
			outcome,
			ReconciliationOutcome::EscalatedIntervention {
				fence: fence.clone(),
				reason: RetentionReason::OutcomeUnknownAfterCrash,
			}
		);
	}
}
