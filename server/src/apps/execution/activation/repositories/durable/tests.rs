use super::*;

#[test]
fn reconcile_candidates_query_stays_unlocked_and_bounded() {
	let sql = reconcile_candidates_query().to_string(PostgresQueryBuilder);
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
