use super::*;

#[tokio::test]
async fn maintenance_upgrades_a_populated_workspace_and_a_rolling_restart_keeps_the_same_work() {
	use aidash_domain::artifact::NewArtifact;
	use reinhardt::db::migrations::executor::DatabaseMigrationExecutor;
	let (fixture, db, ws, person) = workspace().await;
	let (auth, artifact, attempt, ids, due) = test_root(async |outside| {
		let auth = start(&db, outside, ws).await;
		let new = reserve(&db, outside, auth).await;
		let attempt = new.attempt_id;
		change(&db, outside, ws, |s, now| {
			let result = s.publish(
				auth,
				NewArtifact {
					id: Uuid::new_v4().into(),
					name: "preserved.txt".into(),
					sha256: "e".repeat(64),
					size_bytes: 42,
					storage_key: "preserved/1".into(),
					media_type: "text/plain".into(),
					input_version: None,
					completed_range: None,
					files_manifest: None,
				},
				None,
				now,
			)?;
			s.reserve_inference(new, route("primary"), now)?;
			assert!(s.record_usage(attempt, report(321, 45), now)?);
			let mut ids = Vec::new();
			// Equal timestamps force tie breaking by id, independent of insertion order.
			for i in [2, 1] {
				let mut msg = directed(auth.run_id, "pre-upgrade question", NoticePriority::High);
				msg.id = Uuid::from_u128(i).into();
				ids.push(s.post_person(person, auth.task_id, msg, now)?.id);
			}
			record(s, auth, now)?;
			s.wait_model_retry(auth, Duration::seconds(30), now)?;
			Ok((
				auth,
				result.reference(),
				attempt,
				ids,
				now + Duration::seconds(30),
			))
		})
		.await
	})
	.await;
	// Restore the legacy payload format in the isolated clone before reverting just 0009.
	test_root(async |outside| {
		db.workspace_tx(outside, ws, async |tx| {
			for mut row in RunNotices::rows(tx, ws.get()).await? {
				row.payload["excerpt"] = json!("pre-upgrade question");
				row.put(tx).await?;
			}
			for mut row in TaskRuns::rows(tx, ws.get()).await? {
				let context = row.context_state.as_object_mut().unwrap();
				for name in ["inbox", "peer_wait", "peer_wait_history"] {
					context.remove(name);
				}
				row.put(tx).await?;
			}
			Ok(())
		})
		.await
		.unwrap();
	})
	.await;
	let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
	let graph = aidash_test_infra::migrations::load_cached_migrations(&[root]).await;
	let upgrade = graph
		.migrations
		.iter()
		.find(|m| m.app_label == "execution" && m.name == "0009_core_nats_notices_and_peer_wait")
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(fixture.owner_connection.clone());
	executor.apply_migrations(&graph.migrations).await.unwrap();
	let reverted = executor
		.rollback_migrations(std::slice::from_ref(upgrade))
		.await
		.unwrap();
	assert_eq!(reverted.applied.len(), 1);
	let applied = executor.apply_migrations(&graph.migrations).await.unwrap();
	assert_eq!(applied.applied.len(), 1);
	// Subsequent process startup must neither renumber nor reinitialize the Inbox.
	let mut positions = None;
	for _ in 0..2 {
		let store = Store::new(fixture.pool().await, db.blobs.clone());
		let cursors = test_root(async |outside| {
			store
				.transact_task(outside, ws, auth.task_id, |s, _| {
					let t = s.task(auth.task_id)?;
					assert_eq!(t.run(auth.run_id)?.phase, RunPhase::WaitingForOperation);
					assert_eq!(t.retry_waits[&auth.run_id], due);
					assert_eq!(t.artifacts[0].reference(), artifact);
					assert_eq!(t.inboxes[&auth.run_id].unread.len(), 2);
					assert_eq!(
						t.inboxes[&auth.run_id].unread[0].kind.message_id(),
						Some(ids[1])
					);
					assert_eq!((t.messages[0].id, t.messages[0].task_seq), (ids[1], 1));
					assert_eq!((t.messages[1].id, t.messages[1].task_seq), (ids[0], 2));
					assert_eq!(s.reservations[&attempt].actual_nanocredits, Some(321));
					assert_eq!(s.inference_usage[&attempt].input_tokens, Some(45));
					Ok(())
				})
				.await
				.unwrap();
			store
				.workspace_tx(outside, ws, async |tx| {
					let task = Tasks::rows(tx, ws.get()).await?.pop().unwrap();
					let transitions = TaskStateEvents::rows(tx, ws.get()).await?;
					assert_eq!(transitions.len(), 1);
					assert_eq!(transitions[0].stream_seq, task.stream_seq);
					assert_eq!(
						TaskRuns::rows(tx, ws.get()).await?[0].retry_wait_at,
						Some(due)
					);
					let mut msg = Messages::rows(tx, ws.get()).await?;
					msg.sort_by_key(|m| m.task_seq);
					let activity = RunActivities::rows(tx, ws.get()).await?;
					let seq = [
						msg[0].stream_seq,
						msg[1].stream_seq,
						activity[0].stream_seq,
						task.stream_seq,
					];
					assert!(seq[0] > 0 && seq.windows(2).all(|pair| pair[0] < pair[1]));
					Ok(seq)
				})
				.await
				.unwrap()
		})
		.await;
		if let Some(previous) = positions {
			assert_eq!(cursors, previous);
		}
		positions = Some(cursors);
		store.pool.close().await;
		assert!(
			executor
				.apply_migrations(&graph.migrations)
				.await
				.unwrap()
				.applied
				.is_empty()
		);
	}
}

#[tokio::test]
async fn schema_exposes_the_streams_and_partial_deadline_indexes_without_a_scope_override() {
	use reinhardt::{
		db::{backends::TransactionExecutor, orm::execution::convert_values},
		query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
	};
	let (_fixture, db, ws, _) = workspace().await;
	test_root(async |outside| {
		db.workspace_tx(outside, ws, async |tx| {
			// PostgreSQL's index definitions and function registry have no application models.
			let (sql, args) = Query::select()
				.column(Alias::new("indexdef"))
				.from(Alias::new("pg_indexes"))
				.and_where(Expr::col(Alias::new("schemaname")).eq("public"))
				.build(PostgresQueryBuilder);
			let definitions = TransactionExecutor::fetch_all(tx, &sql, convert_values(args))
				.await?
				.into_iter()
				.map(|row| row.get::<String>("indexdef").unwrap())
				.collect::<Vec<_>>();
			for table in ["messages", "run_activities", "task_state_events"] {
				for columns in [
					"workspace_id, stream_seq",
					"workspace_id, task_id, stream_seq",
				] {
					let expected = format!("ON public.{table} USING btree ({columns})");
					assert!(
						definitions.iter().any(|s| s.contains(&expected)),
						"{expected}"
					);
				}
			}
			for (table, key, condition) in [
				("task_runs", "last_progress_at", "phase = 'ready'"),
				(
					"task_runs",
					"lease_expires_at",
					"lease_expires_at IS NOT NULL",
				),
				(
					"task_runs",
					"peer_wait_deadline_at",
					"peer_wait_deadline_at IS NOT NULL",
				),
				("task_runs", "retry_wait_at", "retry_wait_at IS NOT NULL"),
				("work_claims", "expires_at", "released_at IS NULL"),
				("task_help_requests", "created_at", "status = 'waiting'"),
			] {
				let leading = format!("ON public.{table} USING btree ({key},");
				assert!(
					definitions.iter().any(|s| s.contains(&leading)
						&& s.contains(" WHERE ")
						&& s.contains(condition)),
					"{table}.{key} WHERE {condition}"
				);
			}
			let (sql, args) = Query::select()
				.column(Alias::new("proname"))
				.from(Alias::new("pg_proc"))
				.and_where(Expr::col(Alias::new("proname")).eq("backfill_workspace_streams"))
				.build(PostgresQueryBuilder);
			assert!(
				TransactionExecutor::fetch_all(tx, &sql, convert_values(args))
					.await?
					.is_empty()
			);
			Ok(())
		})
		.await
		.unwrap();
	})
	.await;
}
