use crate::native_database::{DatabaseFixture, database};
use crate::run_fixtures::run;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	apps::execution::models::{Run, RunInput, states::RunPhase},
	store::Store,
};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use rstest::{fixture, rstest};
use uuid::Uuid;

#[fixture]
fn terminal_run(mut run: Run) -> Run {
	run.phase = RunPhase::Failed;
	run.causes = serde_json::json!({
		"terminal_cause": {"kind": "harness_failure", "detail": "fixture failure"}
	})
	.into();
	run
}

#[rstest]
#[tokio::test]
async fn terminal_delivery_selects_only_due_remote_inputs(
	#[future] database: DatabaseFixture,
	terminal_run: Run,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.connection.into_postgres().unwrap();
	let store = Store::from_pool(
		pool,
		aidash_domain::nodes::DeploymentId::parse("aidash://local-delivery").unwrap(),
	)
	.await
	.unwrap();
	let mut db = database.lease.handle();
	let mut records = Vec::new();
	// Arrange earlier ineligible rows before two eligible terminal deliveries.
	for (index, (home, phase, delivered, retry, input)) in [
		(
			"aidash://local-delivery",
			RunPhase::Completed,
			false,
			None,
			true,
		),
		(
			"aidash://remote-delivery",
			RunPhase::Ready,
			false,
			None,
			true,
		),
		(
			"aidash://remote-delivery",
			RunPhase::Completed,
			true,
			None,
			true,
		),
		(
			"aidash://remote-delivery",
			RunPhase::Failed,
			false,
			Some(Utc::now() + Duration::hours(1)),
			true,
		),
		(
			"aidash://remote-delivery",
			RunPhase::Cancelled,
			false,
			None,
			false,
		),
		(
			"aidash://remote-delivery",
			RunPhase::Failed,
			false,
			None,
			true,
		),
		(
			"aidash://remote-delivery",
			RunPhase::Cancelled,
			false,
			Some(Utc::now() - Duration::hours(1)),
			true,
		),
	]
	.into_iter()
	.enumerate()
	{
		let run = Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			home_node: format!("{home}/{}", terminal_run.node),
			phase,
			updated_at: Utc::now() + Duration::seconds(index as i64),
			..terminal_run.clone()
		};
		crate::run_fixtures::insert_run(&store.pool, &run).await;
		if input {
			let record = RunInput::build()
				.tenant("acme")
				.seq(index as i64 + 1)
				.run(run.id)
				.sender("human")
				.content("retain this input after terminal completion")
				.message_id(delivered.then(Uuid::new_v4))
				.idempotency_key(format!("input-{index}"))
				.delivery_retry_at(retry)
				.reference_only(false)
				.ask_delivery(None)
				.finish();
			RunInput::objects()
				.create_with_conn(&mut db, &record)
				.await
				.unwrap();
		}
		records.push(run);
	}
	// Act / Assert: LIMIT is applied after all delivery predicates, and enum and
	// metadata round-trips into the worker's delivery contract.
	let first = test_root(async |outside| store.pending_terminal_run_message(outside).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(first.id, records[5].id);
	assert_eq!(first.phase, aidash_server::domain::RunPhase::Failed);
	assert_eq!(first.control, aidash_server::domain::RunControl::Active);
	assert_eq!(first.causes.end_detail(), Some("fixture failure"));
	let mut delivered = RunInput::objects()
		.filter(RunInput::field_run_id().eq(first.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	delivered.message_id = Some(Uuid::new_v4());
	RunInput::objects()
		.update_with_conn(&mut db, &delivered)
		.await
		.unwrap();
	let next = test_root(async |outside| store.pending_terminal_run_message(outside).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(next.id, records[6].id);
	assert_eq!(next.phase, aidash_server::domain::RunPhase::Cancelled);

	// A retry postpones only undelivered inputs belonging to the selected run.
	let before = Utc::now();
	test_root(async |outside| {
		store
			.defer_run_message_delivery(outside, &TEST_FIXTURE, next.id)
			.await
	})
	.await
	.unwrap();
	assert!(
		test_root(async |outside| store.pending_terminal_run_message(outside).await)
			.await
			.unwrap()
			.is_none()
	);
	let postponed = RunInput::objects()
		.filter(RunInput::field_run_id().eq(next.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	let deadline = postponed.delivery_retry_at.unwrap();
	assert!(deadline >= before + Duration::seconds(4));
	assert!(deadline <= Utc::now() + Duration::seconds(6));
	test_root(async |outside| {
		store
			.defer_run_message_delivery(outside, &TEST_FIXTURE, first.id)
			.await
	})
	.await
	.unwrap();
	let already_delivered = RunInput::objects()
		.filter(RunInput::field_run_id().eq(first.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(already_delivered.message_id, delivered.message_id);
	assert_eq!(already_delivered.delivery_retry_at, None);
}

/// The Egress budget path writes events with a restricted login. The same
/// atomic gate must apply even though Egress cannot lock the gate directly.
#[rstest]
#[tokio::test]
async fn egress_event_obeys_the_atomic_gate_without_directory_or_gate_privileges(
	#[future] database: DatabaseFixture,
) {
	use aidash_server::database::{native, runtime};
	use reinhardt::query::Query;

	let db = database.await;
	let scope = db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://gateway-delivery").unwrap(),
	)
	.await
	.unwrap();
	let url = crate::native_database::with_login(&db.url, "aidash_egress");
	let egress = native::Pool::from(
		runtime::connect(&url, 2)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);
	let mut gate = db.begin_fixture().await;
	assert!(
		aidash_server::database::lock_order::scalar_one::<bool>(
			&mut *gate,
			aidash_server::database::lock_order::LockResource::AtomicGate,
			vec![aidash_server::database::lock_order::LockKey::All],
			aidash_server::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column("singleton")
				.from("atomic_gate")
				.to_owned(),
		)
		.await
		.unwrap()
	);
	let mut tx = egress.begin(&scope).await.unwrap();
	let error = store
		.event(
			&mut tx,
			None,
			"execution.budget_exhausted",
			serde_json::json!({"source":"egress"}),
		)
		.await
		.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	tx.rollback().await.unwrap();
	gate.rollback().await.unwrap();

	let mut tx = egress.begin(&scope).await.unwrap();
	store
		.event(
			&mut tx,
			None,
			"execution.budget_exhausted",
			serde_json::json!({"source":"egress"}),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let events = test_root(async |outside| store.events(outside, &scope, 0, None, 10).await)
		.await
		.unwrap();
	assert_eq!(events.len(), 1);
	assert_eq!(events[0].data["source"], "egress");
	let mut denied = egress.begin(&scope).await.unwrap();
	let error = aidash_server::database::lock_order::scalar_one::<bool>(
		&mut *denied,
		aidash_server::database::lock_order::LockResource::AtomicGate,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("singleton")
			.from("atomic_gate")
			.to_owned(),
	)
	.await
	.unwrap_err();
	assert!(error.has_database_code("42501"), "{error:?}");
	denied.rollback().await.unwrap();
}
