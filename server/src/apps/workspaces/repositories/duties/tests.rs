use super::*;

#[test]
fn a_later_page_of_due_schedules_keeps_every_due_condition() {
	// Arrange: a page that ended at a time with microseconds.
	let now: DateTime<Utc> = "2026-11-17T00:00:00Z".parse().unwrap();
	let at: DateTime<Utc> = "2026-11-16T23:59:30.123456Z".parse().unwrap();
	let id = Uuid::from_u128(7);
	// Act
	let sql = due_query(now, Some((at, id)), 32);
	// Assert: the keyset is one group ANDed with the due predicates, and the
	// cursor keeps its microseconds, so no row is read twice or skipped.
	assert!(
		sql.contains(r#""halt" IS NULL AND "next_fire_at" <= "#),
		"{sql}"
	);
	assert!(sql.contains(r#" OR ("next_fire_at" = "#), "{sql}");
	assert!(sql.contains("23:59:30.123456"), "{sql}");
	assert!(
		sql.ends_with(r#"ORDER BY "next_fire_at" ASC, "id" ASC LIMIT 32"#),
		"{sql}"
	);
}

#[test]
fn keeps_existing_halt_preserves_prior_reasons_per_stop_rule() {
	assert!(!keeps_existing_halt(Halt::ThreadDeleted, None));
	assert!(keeps_existing_halt(Halt::ThreadDeleted, Some(Halt::Paused)));
	assert!(keeps_existing_halt(
		Halt::ScratchSpaceUnusable,
		Some(Halt::Paused)
	));
	assert!(keeps_existing_halt(
		Halt::RequesterLeft,
		Some(Halt::RequesterLeft)
	));
	assert!(keeps_existing_halt(
		Halt::RequesterLeft,
		Some(Halt::TenantDeleted)
	));
	assert!(!keeps_existing_halt(
		Halt::RequesterLeft,
		Some(Halt::Paused)
	));
	assert!(keeps_existing_halt(Halt::TenantDeleted, Some(Halt::Paused)));
}

#[test]
fn stop_candidate_query_discovers_unlocked_in_primary_key_order() {
	let thread = Uuid::from_u128(11);
	let (select, halt, reason, skip_locked) =
		stop_candidate_query("acme", Stop::Thread(thread)).unwrap();
	let sql = select.to_string(PostgresQueryBuilder);
	assert_eq!(halt, Halt::ThreadDeleted);
	assert!(reason.is_none());
	assert!(skip_locked);
	assert!(
		!sql.contains(concat!("FOR ", "UPDATE")) && !sql.contains(concat!("FOR NO KEY ", "UPDATE")),
		"stop candidate discovery must stay unlocked: {sql}"
	);
	assert!(
		sql.contains(r#"SELECT "id", "halt" FROM "duties""#),
		"{sql}"
	);
	assert!(sql.ends_with(r#"ORDER BY "id" ASC"#), "{sql}");

	assert!(stop_candidate_query("acme", Stop::Flow(&[])).is_none());
	let (_, _, _, flow_skip_locked) =
		stop_candidate_query("acme", Stop::Flow(&[Uuid::from_u128(1)])).unwrap();
	assert!(!flow_skip_locked);
}

#[rstest::rstest]
#[case::requester(Stop::Requester("alice"), r#""requester" = 'alice'"#)]
#[case::thread(Stop::Thread(Uuid::from_u128(3)), r#""thread_id" = "#)]
#[case::space(
	Stop::ScratchSpace(Uuid::from_u128(4), "gone"),
	r#""scratch_space_id" = "#
)]
#[case::flow(Stop::Flow(&[Uuid::from_u128(5)]), r#""id" IN "#)]
fn the_lock_asks_again_for_what_discovery_asked(#[case] stop: Stop<'_>, #[case] filter: &str) {
	// A Duty that moved to another space, Thread or Requester between discovery
	// and the lock no longer matches, so it is not stopped for the old one.
	let (discovery, ..) = stop_candidate_query("acme", stop).unwrap();
	let mut lock = Query::select();
	lock.column(Alias::new("id"));
	reached(&mut lock, "acme", stop);
	for sql in [
		discovery.to_string(PostgresQueryBuilder),
		lock.to_string(PostgresQueryBuilder),
	] {
		assert!(sql.contains(filter), "{sql}");
		assert!(sql.contains(r#""tenant" = 'acme'"#), "{sql}");
	}
}
