//! Cross-Node `queue_delivery_read` and `queue_delivery_decide` relay gate tests (ADR 0212).
use super::*;
use aidash_server::database::fixture::PoolFixture as _;

use aidash_server::database::native::query_scalar;
use reinhardt::query::{ExprTrait as _, Func, QueryStatementBuilder as _};

async fn count_rows(p: &Pair, table: &str, column: &str) -> i64 {
	let ids = if column == "grant_id" {
		vec![p.grant]
	} else {
		vec![p.grant, p.admission]
	};
	query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col(Alias::new(column)).into()))
			.from(Alias::new(table))
			.and_where(Expr::col(Alias::new(column)).is_in(ids.into_iter().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(p.a.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap()
}

async fn counts_zero_read_grants(p: &Pair) {
	for (table, column) in [
		("authorization_remote_outputs", "grant_id"),
		("authorization_run_reads", "run_id"),
		("authorization_run_remote_reads", "run_id"),
	] {
		assert_eq!(
			count_rows(p, table, column).await,
			0,
			"unexpected grant in {table}"
		);
	}
}

async fn set_claim(p: &Pair, owner: Option<&str>) {
	let status = if owner.is_some() { "CLAIMED" } else { "OPEN" };
	let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("status"), status)
				.value(Alias::new("owner"), Expr::value(owner.map(str::to_owned)))
				.and_where(Expr::col("id").eq(Expr::value(p.task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn scoped_delivery_commands_enforce_binding_actor_and_revocation_without_read_grants(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let destination = common::default_node(&p.a.store, "acme").await;
	let send =
		async |subject: &str, operation: &str, grant_id: Uuid, admission_id: Uuid, data: Value| {
			common::peer_request(
				&p.aa,
				(&p.b, "acme"),
				&destination,
				subject,
				"/federation/v0.1/scoped/execution/commands",
				json!({
					"grant_id": grant_id,
					"admission_id": admission_id,
					"operation": operation,
					"data": data,
				}),
			)
			.await
		};
	let unknown_delivery = Uuid::new_v4();

	// 1. Wire validation failures return 400.
	let (status, body) = send(
		"",
		"queue_delivery_read",
		p.grant,
		p.admission,
		json!({"delivery_ref": unknown_delivery, "extra": true}),
	)
	.await;
	assert_eq!(status, 400, "{body}");

	let (status, body) = send(
		"",
		"queue_delivery_decide",
		p.grant,
		p.admission,
		json!({
			"delivery_ref": unknown_delivery,
			"expected_version": -1,
			"decision": "accept",
			"key": "k-neg"
		}),
	)
	.await;
	assert_eq!(status, 400, "{body}");

	let (status, body) = send(
		"",
		"queue_delivery_decide",
		p.grant,
		p.admission,
		json!({
			"delivery_ref": unknown_delivery,
			"expected_version": 0,
			"decision": "reject",
			"reason": "other",
			"explanation": "a".repeat(1025),
			"key": "k-long"
		}),
	)
	.await;
	assert_eq!(status, 400, "{body}");

	// 2. Grant, admission, run_id, and subject bindings are strictly enforced.
	let (status, body) = send(
		"",
		"queue_delivery_read",
		p.grant,
		Uuid::new_v4(),
		json!({"delivery_ref": unknown_delivery}),
	)
	.await;
	assert_eq!(status, 403, "{body}");

	let (status, body) = send(
		"",
		"queue_delivery_read",
		Uuid::new_v4(),
		p.admission,
		json!({"delivery_ref": unknown_delivery}),
	)
	.await;
	assert_eq!(status, 403, "{body}");

	let (status, body) = send(
		"",
		"queue_delivery_read",
		p.grant,
		p.admission,
		json!({"delivery_ref": unknown_delivery, "run_id": Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 403, "{body}");

	let (status, body) = send(
		"bob",
		"queue_delivery_read",
		p.grant,
		p.admission,
		json!({"delivery_ref": unknown_delivery}),
	)
	.await;
	assert_eq!(status, 403, "{body}");

	// 3. A Task owned by another actor refuses both read and decide.
	let other = aidash_domain::agent_subject(&node_of(&p.b), "other", "1.0.0");
	set_claim(&p, Some(&other)).await;
	for (op, data) in [
		(
			"queue_delivery_read",
			json!({"delivery_ref": unknown_delivery}),
		),
		(
			"queue_delivery_decide",
			json!({
				"delivery_ref": unknown_delivery,
				"expected_version": 0,
				"decision": "accept",
				"key": "k-wrong-owner"
			}),
		),
	] {
		let (status, body) = send("", op, p.grant, p.admission, data).await;
		assert_eq!(status, 403, "{body}");
	}
	set_claim(&p, None).await;

	// 4. Neither a Node nor a mapped subject may use an unbound reference.
	for subject in ["", "alice"] {
		let (status, body) = send(
			subject,
			"queue_delivery_read",
			p.grant,
			p.admission,
			json!({"delivery_ref": unknown_delivery, "run_id": p.admission}),
		)
		.await;
		assert!(matches!(status, 403 | 404), "unexpected {status}: {body}");
	}
	counts_zero_read_grants(&p).await;

	// 5. Grant revocation blocks subsequent queue_delivery_read and queue_delivery_decide calls.
	let (status, revoked) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");

	for (op, data) in [
		(
			"queue_delivery_read",
			json!({"delivery_ref": unknown_delivery}),
		),
		(
			"queue_delivery_decide",
			json!({
				"delivery_ref": unknown_delivery,
				"expected_version": 0,
				"decision": "accept",
				"key": "k-revoked"
			}),
		),
	] {
		let (status, body) = send("", op, p.grant, p.admission, data).await;
		assert_eq!(status, 403, "{body}");
	}
	let replay_rows = count_rows(&p, "authorization_remote_commands", "grant_id").await;
	assert_eq!(replay_rows, 0, "rejected decisions must not persist replay");
	counts_zero_read_grants(&p).await;

	p.close().await;
}
