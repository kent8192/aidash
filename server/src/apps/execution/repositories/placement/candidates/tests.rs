use super::*;

#[test]
fn eligible_query_stays_unlocked_and_projects_only_scheduling_fields() {
	let space = Uuid::from_u128(77);
	for command in [false, true] {
		let sql = eligible_query(command, Some(space)).to_string(PostgresQueryBuilder);
		assert!(
			!sql.contains(concat!("FOR ", "UPDATE"))
				&& !sql.contains(concat!("FOR NO KEY ", "UPDATE")),
			"eligible_query must stay unlocked (command={command}): {sql}"
		);
		assert!(!sql.contains(r#""context""#), "{sql}");
		assert!(sql.contains(&space.to_string()), "{sql}");
	}
}
