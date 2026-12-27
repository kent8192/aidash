//! Refusal evidence of the Marketplace handoff, against PostgreSQL.
use super::*;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	authorization::{Authorization, identity::SubjectIdentity},
	database::native,
	store::Store,
};
use reinhardt::query::{
	Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::{Value, json};

/// The work's backend dies before its rollback, so the caller's token is
/// poisoned. The refusal is still the answer, and its evidence is durable.
#[rstest::rstest]
#[tokio::test]
async fn a_refusal_is_recorded_when_its_rollback_cannot_be_confirmed(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let store = Store::from_pool(
		pool.fixture_driver().clone(),
		"aidash://marketplace-test".parse().unwrap(),
	)
	.await
	.unwrap();
	let authorization = Authorization { pool: pool.clone() };
	authorization
		.replace(
			"acme",
			0,
			serde_json::from_value(json!({
				"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[]
			}))
			.unwrap(),
			"fixture",
		)
		.await
		.unwrap();
	let issued = crate::database::test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: issued.credential.id,
		tenant: "acme".into(),
		subject: "alice".into(),
	};

	let refused = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			with_handoff(outside, &store, &identity, false, async |access| {
				let pid = Query::select()
					.expr(SimpleExpr::FunctionCall(
						"pg_backend_pid".into_iden(),
						vec![],
					))
					.to_string(PostgresQueryBuilder);
				let victim: i32 = native::query_scalar(&pid)
					.scalar_one(access.tx.as_mut())
					.await?;
				let terminate = Query::select()
					.expr(SimpleExpr::FunctionCall(
						"pg_terminate_backend".into_iden(),
						vec![Expr::value(victim).into(), Expr::value(5000_i64).into()],
					))
					.to_string(PostgresQueryBuilder);
				let exited: bool = sqlx::query_scalar(&terminate)
					.fetch_one(pool.fixture_driver())
					.await
					.unwrap();
				assert!(exited);
				Err::<Value, _>(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))
			})
			.await
			.map(drop)
		},
	))
	.await;
	assert!(
		matches!(&refused, Err(error) if error.is_forbidden()),
		"{refused:?}"
	);

	let audits = Query::select()
		.column("data")
		.from("events")
		.and_where(Expr::col("kind").eq("marketplace.audit"))
		.to_string(PostgresQueryBuilder);
	let recorded: Vec<Value> = sqlx::query_scalar(&audits)
		.fetch_all(pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(recorded.len(), 1, "{recorded:?}");
	assert_eq!(recorded[0]["outcome"], "denied");
	assert_eq!(recorded[0]["actor"], "alice");
}
