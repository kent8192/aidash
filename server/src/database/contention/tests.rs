use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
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

/// #1847 acceptance: a refused NOWAIT names the transaction that held the row,
/// by the operation and the line that opened it.
#[rstest]
#[tokio::test]
async fn a_refused_row_lock_names_its_holder(#[future] database: DatabaseFixture) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let row = Uuid::now_v7();
	// The server role cannot create tables; the owner sets up the probe.
	for ddl in [
		"CREATE TABLE contention_probe (id uuid PRIMARY KEY)".to_owned(),
		"GRANT SELECT, UPDATE ON contention_probe TO PUBLIC".to_owned(),
		format!("INSERT INTO contention_probe (id) VALUES ('{row}')"),
	] {
		database
			.owner_connection
			.execute(ddl.as_str(), vec![])
			.await
			.unwrap();
	}
	let scope = TenancyScope::NoTenant;
	let mut holder = operation("holder", pool.begin(&scope)).await.unwrap();
	native::query("SELECT id FROM contention_probe WHERE id = $1 FOR UPDATE")
		.bind(row)
		.execute(&mut *holder)
		.await
		.unwrap();

	// Act
	let mut refused = operation("refused", pool.begin(&scope)).await.unwrap();
	let error = operation("refused", row_lock(&mut refused, row))
		.await
		.unwrap_err();
	let report = wait_for_report(row).await;
	holder.rollback().await.unwrap();
	refused.rollback().await.unwrap();

	// Assert
	assert!(error.has_database_code("55P03"), "{error:?}");
	assert_eq!(report.refused_operation, "refused");
	let names: Vec<_> = report
		.holders
		.iter()
		.filter_map(|holder| holder.application_name.as_deref())
		.collect();
	assert!(
		names
			.iter()
			.any(|name| name.starts_with("aidash:holder@tests.rs:")),
		"{report:?}"
	);
}

async fn row_lock(tx: &mut native::Transaction, row: Uuid) -> crate::Result<()> {
	super::row(
		"contention_probe",
		row,
		native::query("SELECT id FROM contention_probe WHERE id = $1 FOR UPDATE NOWAIT")
			.bind(row)
			.execute(&mut **tx),
	)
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
