use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::native;
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn names_a_transaction_by_operation_and_caller() {
	// Act
	let name = operation("complete", async {
		application_name(Some(Location::caller()))
	})
	.await;

	// Assert
	assert!(name.starts_with("aidash:complete@tests.rs:"), "{name}");
}

#[rstest]
#[tokio::test]
async fn keeps_an_application_name_within_the_postgresql_limit() {
	// Arrange
	const LONG: &str = "an_operation_label_long_enough_to_push_the_name_past_the_limit";

	// Act
	let name = operation(LONG, async { application_name(Some(Location::caller())) }).await;
	let unlabelled = application_name(None);

	// Assert
	assert_eq!(name.len(), NAME_LIMIT, "{name}");
	assert!(name.starts_with("aidash:an_operation_label"), "{name}");
	assert_eq!(unlabelled, "aidash:unlabelled");
}

#[rstest]
#[case(r#"could not obtain lock on row in relation "threads""#, "threads")]
#[case("deadlock detected", "unknown")]
fn reads_the_relation_of_a_refusal(#[case] message: &str, #[case] relation: &str) {
	assert_eq!(relation_of(message), relation);
}

/// #1847 acceptance: a refused NOWAIT names the transactions that held the
/// row, by the operation and the line that opened them. Shared holders (the
/// foreign-key `KEY SHARE` case) sit behind a multixact. Each case has its own
/// table, because holder samples are rate-limited per table.
#[rstest]
#[case::one_exclusive_holder("contention_probe", "FOR UPDATE", 1)]
#[case::two_shared_holders("contention_shared_probe", "FOR SHARE", 2)]
#[tokio::test]
async fn a_refused_row_lock_names_its_holders(
	#[future] database: DatabaseFixture,
	#[case] table: &'static str,
	#[case] mode: &str,
	#[case] holders: usize,
) {
	// Arrange
	let database = database.await;
	let server = database.pool().await;
	let url = crate::apps::execution::test_database::with_login(&database.url, "aidash_worker");
	let worker = native::Pool::from(
		crate::database::runtime::connect(&url, 4)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);
	// Exercise both directions with the real logins. Multiple holders at the
	// same site have identical visible fields when xact_start is redacted.
	let (holding, sampling) = if holders == 1 {
		(&server, &worker)
	} else {
		(&worker, &server)
	};
	let row = Uuid::now_v7();
	// The server role cannot create tables; the owner sets up the probe.
	for ddl in [
		format!("CREATE TABLE {table} (id uuid PRIMARY KEY)"),
		format!("GRANT SELECT, UPDATE ON {table} TO PUBLIC"),
		format!("INSERT INTO {table} (id) VALUES ('{row}')"),
	] {
		database
			.owner_connection
			.execute(ddl.as_str(), vec![])
			.await
			.unwrap();
	}
	let scope = TenancyScope::NoTenant;
	let mut held = Vec::new();
	for _ in 0..holders {
		let mut holder = operation("holder", holding.begin(&scope)).await.unwrap();
		native::query(&format!("SELECT id FROM {table} WHERE id = $1 {mode}"))
			.bind(row)
			.execute(&mut *holder)
			.await
			.unwrap();
		held.push(holder);
	}

	// Act
	let mut refused = operation("refused", sampling.begin(&scope)).await.unwrap();
	let error = operation("refused", row_lock(&mut refused, table, row))
		.await
		.unwrap_err();
	let report = wait_for_report(row).await;
	for holder in held {
		holder.rollback().await.unwrap();
	}
	refused.rollback().await.unwrap();

	// Assert
	assert!(error.has_database_code("55P03"), "{error:?}");
	assert_eq!(report.refused_operation, "refused");
	let named = report
		.holders
		.iter()
		.filter_map(|holder| holder.application_name.as_deref())
		.filter(|name| name.contains("aidash:holder@tests.rs:"))
		.count();
	assert_eq!(named, holders, "{report:?}");
	for holder in &report.holders {
		assert_eq!(holder.state, None);
		assert_eq!(holder.holder_transaction_age_seconds, None);
	}
}

async fn row_lock(
	tx: &mut native::Transaction,
	table: &'static str,
	row: Uuid,
) -> crate::Result<()> {
	let sql = format!("SELECT id FROM {table} WHERE id = $1 FOR UPDATE NOWAIT");
	super::row(table, row, native::query(&sql).bind(row).execute(&mut **tx))
		.await
		.map(|_| ())
}

async fn wait_for_report(row: Uuid) -> HolderReport {
	for _ in 0..100 {
		if let Some(report) = recent_holders()
			.into_iter()
			.find(|report| report.row == row)
		{
			return report;
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	panic!("no holder report for {row}");
}
