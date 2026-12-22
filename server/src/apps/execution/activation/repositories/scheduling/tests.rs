use super::*;
use reinhardt::core::exception::DatabaseErrorKind;
use rstest::rstest;

#[rstest]
#[case::no_expiry(None)]
#[case::expiring(Some(DateTime::from_timestamp(1_800_000_000, 0).unwrap()))]
fn approval_projection_preserves_nullable_expiry(#[case] expires_at: Option<DateTime<Utc>>) {
	let mut row = Row::new();
	row.insert("state".into(), QueryValue::String("APPROVED".into()));
	row.insert(
		"expires_at".into(),
		expires_at.map_or(QueryValue::Null, QueryValue::Timestamp),
	);

	let decoded = approval(row).unwrap();

	assert_eq!(decoded.state, "APPROVED");
	assert_eq!(decoded.expires_at, expires_at);
}

#[rstest]
#[case::missing(None, DatabaseErrorKind::ColumnNotFound)]
#[case::invalid(Some(QueryValue::String("invalid".into())), DatabaseErrorKind::Type)]
fn approval_projection_rejects_missing_or_invalid_expiry(
	#[case] expires_at: Option<QueryValue>,
	#[case] kind: DatabaseErrorKind,
) {
	let mut row = Row::new();
	row.insert("state".into(), QueryValue::String("APPROVED".into()));
	if let Some(value) = expires_at {
		row.insert("expires_at".into(), value);
	}

	let error = approval(row).err().expect("invalid expiry must fail");

	let Error::Framework(error) = error else {
		panic!("expected the native database error");
	};
	assert_eq!(error.database_error().unwrap().kind(), kind);
}

#[rstest]
fn approval_projection_requires_a_state_even_without_expiry() {
	let mut row = Row::new();
	row.insert("expires_at".into(), QueryValue::Null);

	let error = approval(row).err().expect("missing state must fail");

	let Error::Framework(error) = error else {
		panic!("expected the native database error");
	};
	assert_eq!(
		error.database_error().unwrap().kind(),
		DatabaseErrorKind::ColumnNotFound
	);
}

#[rstest]
#[case::front(None)]
#[case::resumed(Some((DateTime::from_timestamp(1_800_000_000, 0).unwrap(), Uuid::nil())))]
fn fair_page_takes_no_row_locks(#[case] cursor: RecoveryCursor) {
	let sql = fair_page(PersistedCapability::supported(), cursor).to_string(PostgresQueryBuilder);
	assert!(
		!sql.contains(concat!("FOR ", "UPDATE")) && !sql.contains(concat!("FOR NO KEY ", "UPDATE")),
		"fair_page must stay unlocked so un-due WAITING Runs never block writers: {sql}"
	);
	assert!(
		sql.contains("UNION"),
		"expected index-backed UNION branches: {sql}"
	);
	assert!(
		sql.contains("run_inputs"),
		"expected direct run_inputs branch: {sql}"
	);
}

#[test]
fn capability_count_and_offered_check_use_the_candidate_prefilter() {
	let count = uncovered(&[]).to_string(PostgresQueryBuilder);
	let offered = offered_query(&[Uuid::from_u128(7)]).to_string(PostgresQueryBuilder);
	for sql in [count, offered] {
		assert!(sql.contains("UNION"), "{sql}");
		assert!(sql.contains("wake_kind"), "{sql}");
		assert!(!sql.contains(concat!("FOR ", "UPDATE")), "{sql}");
	}
}

#[test]
fn wake_deadlines_query_covers_all_three_deadline_sources_without_locking() {
	let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
	let sql = wake_deadlines_query(now).to_string(PostgresQueryBuilder);
	assert!(
		!sql.contains(concat!("FOR ", "UPDATE")) && !sql.contains(concat!("FOR NO KEY ", "UPDATE")),
		"wake_deadlines_query must stay unlocked: {sql}"
	);
	assert!(sql.contains("next_wake_at"), "{sql}");
	assert!(sql.contains("run_activations"), "{sql}");
	assert!(sql.contains("due_at"), "{sql}");
	assert!(sql.contains("run_leases"), "{sql}");
	assert!(sql.contains("until"), "{sql}");
}

#[rstest]
#[case::front(None)]
#[case::resumed(Some(Uuid::from_u128(42)))]
fn waiting_audit_page_walks_by_primary_key_without_locking(#[case] after: AuditCursor) {
	let sql = waiting_audit_page_query(PersistedCapability::supported(), after)
		.to_string(PostgresQueryBuilder);
	assert!(
		!sql.contains(concat!("FOR ", "UPDATE")) && !sql.contains(concat!("FOR NO KEY ", "UPDATE")),
		"waiting_audit_page_query must stay unlocked: {sql}"
	);
	assert!(
		!sql.contains("UNION"),
		"waiting_audit_page_query must bypass candidate_union(): {sql}"
	);
	assert!(sql.contains(r#""phase" = 'WAITING'"#), "{sql}");
	assert!(sql.contains(r#"ORDER BY "id" ASC LIMIT 128"#), "{sql}");
	assert_eq!(sql.contains(r#""id" > '"#), after.is_some(), "{sql}");
}

#[rstest]
fn team_wait_event_condition_includes_terminal_statuses_and_deliverable_duty_events() {
	let member = Uuid::from_u128(42);
	let sql = Query::select()
		.column(Alias::new("generation"))
		.from(Alias::new("run_activations"))
		.cond_where(team_wait_event_condition(&[member]))
		.to_string(PostgresQueryBuilder);
	for status in ["COMPLETED", "FAILED", "CANCELLED", "ABANDONED", "BLOCKED"] {
		assert!(
			sql.contains(&format!("thread_task:{member}:{status}")),
			"missing {status} in {sql}"
		);
	}
	assert!(sql.contains("duty_events"), "{sql}");
	assert!(sql.contains("duty_plan_waits"), "{sql}");
	assert!(sql.contains("CASE WHEN"), "{sql}");

	let empty_sql = Query::select()
		.column(Alias::new("generation"))
		.from(Alias::new("run_activations"))
		.cond_where(team_wait_event_condition(&[]))
		.to_string(PostgresQueryBuilder);
	assert!(!empty_sql.contains("thread_task:"), "{empty_sql}");
	assert!(empty_sql.contains("duty_events"), "{empty_sql}");
}

#[path = "tests/live.rs"]
mod live;
