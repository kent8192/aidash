use super::*;

#[test]
fn claim_deletions_update_batches_all_ids_in_one_statement() {
	let ids = [Uuid::from_u128(1), Uuid::from_u128(2)];
	let due = DateTime::from_timestamp(1_800_000_060, 0).unwrap();
	let sql = claim_deletions_update(&ids, due).to_string(PostgresQueryBuilder);
	assert!(
		sql.starts_with(r#"UPDATE "duty_webhook_secret_deletions" SET "due_at" = "#),
		"{sql}"
	);
	assert!(sql.contains(r#"WHERE "id" IN ("#), "{sql}");
	assert!(sql.contains(&ids[0].to_string()), "{sql}");
	assert!(sql.contains(&ids[1].to_string()), "{sql}");
}

#[test]
fn fanout_waits_update_batches_all_matched_ids_in_one_statement() {
	let ids = [Uuid::from_u128(10), Uuid::from_u128(20)];
	let event = Uuid::from_u128(99);
	let sql = fanout_waits_update(&ids, event).to_string(PostgresQueryBuilder);
	assert!(
		sql.starts_with(r#"UPDATE "duty_plan_waits" SET "event_id" = "#),
		"{sql}"
	);
	assert!(sql.contains(r#"WHERE "id" IN ("#), "{sql}");
	assert!(sql.contains(&event.to_string()), "{sql}");
	assert!(sql.contains(&ids[0].to_string()), "{sql}");
	assert!(sql.contains(&ids[1].to_string()), "{sql}");
}

#[test]
fn queue_webhook_deletions_insert_batches_rows_and_skips_empty() {
	let due = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
	assert!(queue_webhook_deletions_insert(&[], due).is_none());
	let rows = [("acme", Uuid::from_u128(3)), ("beta", Uuid::from_u128(4))];
	let sql = queue_webhook_deletions_insert(&rows, due)
		.unwrap()
		.to_string(PostgresQueryBuilder);
	assert!(
		sql.starts_with(
			r#"INSERT INTO "duty_webhook_secret_deletions" ("tenant", "id", "due_at") VALUES "#
		),
		"{sql}"
	);
	assert!(sql.contains("acme") && sql.contains("beta"), "{sql}");
	assert!(sql.contains(&rows[0].1.to_string()), "{sql}");
	assert!(sql.contains(&rows[1].1.to_string()), "{sql}");
}
