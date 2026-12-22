use super::*;

#[test]
fn reconcile_candidates_query_stays_unlocked_and_bounded() {
	let sql = reconcile_candidates_query(None).to_string(PostgresQueryBuilder);
	assert!(
		!sql.contains(concat!("FOR ", "UPDATE"))
			&& !sql.contains(concat!("FOR KEY ", "SHARE"))
			&& !sql.contains(concat!("FOR NO KEY ", "UPDATE")),
		"Phase 1 reconcile discovery must stay unlocked: {sql}"
	);
	assert!(
		sql.contains(r#"ORDER BY "updated_at" ASC, "id" ASC LIMIT 128"#),
		"{sql}"
	);
	assert!(sql.contains("run_activations"), "{sql}");
	let resumed = reconcile_candidates_query(Some((chrono::Utc::now(), Uuid::from_u128(9))))
		.to_string(PostgresQueryBuilder);
	assert!(resumed.contains(r#""updated_at" > "#), "{resumed}");
	assert!(resumed.contains(r#""id" > "#), "{resumed}");
}

#[rstest::rstest]
#[case::claimed_first(0, Some(40))]
#[case::claimed_second(1, Some(1))]
#[case::failed_second(2, Some(2))]
#[case::none_left(3, Some(90))]
fn the_cursor_never_passes_an_untried_candidate(
	#[case] used: usize,
	#[case] expected: Option<u128>,
) {
	let candidates = [1, 2, 3].map(|id| CandidateRef {
		id: Uuid::from_u128(id),
		revision: 0,
		updated_at: chrono::Utc::now(),
	});
	let position = resume_after(
		&candidates,
		used,
		Some(Uuid::from_u128(40)),
		Some(Uuid::from_u128(90)),
		|candidate| candidate.id,
	);
	assert_eq!(position, expected.map(Uuid::from_u128));
}

#[test]
fn claimed_refresh_query_orders_deterministically_and_bounds_due_rows() {
	let sql = claimed_refresh_query().to_string(PostgresQueryBuilder);
	assert!(sql.contains(r#""state" = 'claimed'"#), "{sql}");
	assert!(sql.contains(r#""due_at" <= CURRENT_TIMESTAMP"#), "{sql}");
	assert!(
		sql.contains(r#"ORDER BY "due_at" ASC, "generation" ASC LIMIT 64"#),
		"{sql}"
	);
}
