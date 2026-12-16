//! Independent sweep attempts against the server-owned Task Layer machines.
use super::{machines::Rig, *};

#[rstest::rstest]
#[tokio::test]
async fn sweep_implicit_write_wait_is_bounded_and_does_not_change_foreground_transactions(
	#[future] database: DatabaseFixture,
) {
	use crate::database::{native, sweep};
	use reinhardt::query::{IntoIden as _, SimpleExpr};

	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (layer, _) = rig.place(rig.task().await).await;
	let pod = rig.rows(layer).await.pod.unwrap();
	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod.id))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(rows.len(), 1);
	let setting = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"current_setting".into_iden(),
			vec![Expr::value("lock_timeout").into()],
		))
		.to_string(PostgresQueryBuilder);
	let ordinary: String = native::query_scalar(&setting)
		.scalar_one(&mut *holder)
		.await
		.unwrap();

	let mut bounded = sweep::bounded(rig.store.control_pool.begin(&rig.scope))
		.await
		.unwrap();
	let budget: String = native::query_scalar(&setting)
		.scalar_one(&mut *bounded)
		.await
		.unwrap();
	assert_eq!(budget, "1ms");
	let update = Query::update()
		.table("execution_task_pods")
		.value("last_active_at", Utc::now())
		.and_where(Expr::col("id").eq(Expr::value(pod.id)))
		.to_string(PostgresQueryBuilder);
	let result = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		native::query(&update).execute(&mut *bounded),
	)
	.await
	.expect("implicit UPDATE must yield");
	let Err(error) = result else {
		panic!("updated a locked Pod")
	};
	assert!(sweep::busy(&error), "{error}");
	assert!(error.is_transient_database());
	bounded.rollback().await.unwrap();
	holder.rollback().await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let restored: String = native::query_scalar(&setting)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(restored, ordinary);
	tx.commit().await.unwrap();
	assert_eq!(rig.rows(layer).await.pod.unwrap(), pod);
}
