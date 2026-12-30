//! Compile the same wait predicate for scheduling and delivery.
use aidash_domain::{
	WaitFilter,
	context::recovery::Failure,
	run_input::{InputWakeFilter, RunInputKind},
};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoIden, Query, SelectStatement, SimpleExpr,
};
use uuid::Uuid;

/// The inputs of `run` after `seq` that wake a wait on `filter`. Every reader
/// starts here: every input wakes `Any`, so that filter adds no condition, and
/// an empty one would leave an `AND` with nothing behind it (#2755).
pub(crate) fn waking_inputs(run: Uuid, seq: i64, filter: InputWakeFilter) -> SelectStatement {
	// orm-query-exception: readers add their own columns and bounds, or put it in an EXISTS
	let mut query = Query::select();
	query
		.from(Alias::new("run_inputs"))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("seq").gt(Expr::value(seq)));
	let condition = inputs(filter);
	if !condition.is_empty() {
		query.cond_where(condition);
	}
	query
}

fn inputs(filter: InputWakeFilter) -> Condition {
	if filter == InputWakeFilter::ConductorReply {
		let literal = aidash_domain::run_input::CONDUCTOR_REPLY_PREFIX
			.replace('\\', "\\\\")
			.replace('%', "\\%")
			.replace('_', "\\_");
		return Condition::all().add(Expr::col("idempotency_key").like(format!("{literal}%")));
	}
	let mut condition = Condition::all();
	for &(prefix, kind) in RunInputKind::PREFIXES {
		if !kind.wakes(filter) {
			let literal = prefix
				.replace('\\', "\\\\")
				.replace('%', "\\%")
				.replace('_', "\\_");
			condition = condition.add(Expr::col("idempotency_key").not_like(format!("{literal}%")));
		}
	}
	condition
}

fn deliverable_duty_event_condition() -> Condition {
	let observed = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("duty_plan_waits"))
		.and_where(Expr::col(("duty_plan_waits", "tenant")).equals(("run_activations", "tenant")))
		.and_where(Expr::col(("duty_plan_waits", "run_id")).equals(("run_activations", "run_id")))
		.and_where(Expr::col(("duty_plan_waits", "event_id")).equals(("duty_events", "id")))
		.to_owned();
	// PostgreSQL substring returns NULL on a non-match. Only the captured UUID
	// reaches the cast, independent of the planner's predicate evaluation order.
	let id = SimpleExpr::FunctionCall(
		"substring".into_iden(),
		vec![
			Expr::col(("run_activations", "reason")).into(),
			Expr::value(
				"^duty_event:([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})$",
			)
			.into(),
		],
	)
	.cast_as(Alias::new("uuid"));
	let delivered = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("duty_events"))
		.and_where(Expr::col(("duty_events", "tenant")).equals(("run_activations", "tenant")))
		.and_where(Expr::col(("duty_events", "id")).eq(id))
		.cond_where(
			Condition::any()
				.add(Expr::col(("duty_events", "run_id")).equals(("run_activations", "run_id")))
				.add(Expr::exists(observed)),
		)
		.to_owned();
	Condition::all().add(Expr::exists(delivered))
}

pub(crate) fn matching(run: Uuid, after: i64, filter: &WaitFilter) -> SelectStatement {
	let mut reasons = Condition::any().add(deliverable_duty_event_condition());
	for label in Failure::TASK_INTERVENTIONS {
		reasons =
			reasons.add(Expr::col("reason").like(format!(r"{}:%", label.replace('_', r"\_"))));
	}
	if let Some(tasks) = filter.tasks() {
		for task in tasks {
			for status in WaitFilter::ENDING {
				reasons =
					reasons.add(Expr::col("reason").eq(format!("thread_task:{task}:{status}")));
			}
		}
	} else if filter.wakes_on_events() {
		reasons = reasons.add(Expr::col("reason").like(r"thread\_task:%"));
	}
	// A Participant gated on its Conductor Request wakes for its reply input
	// only (ADR 0240 §2); no Thread Task change wakes it.
	Query::select()
		.from(Alias::new("run_activations"))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("generation").gt(Expr::value(after)))
		.cond_where(reasons)
		.to_owned()
}

#[derive(Default)]
pub(super) struct Page {
	pub entries: Vec<(i64, String)>,
	pub has_more: bool,
}
impl Page {
	pub fn accept(&mut self, generation: i64, reason: String) -> bool {
		if let Some((task, _)) = task_change(&reason)
			&& let Some(i) = self
				.entries
				.iter()
				.position(|(_, old)| task_change(old).is_some_and(|(id, _)| id == task))
		{
			self.entries.remove(i);
		}
		if self.entries.len() == 32 {
			self.has_more = true;
			return false;
		}
		self.entries.push((generation, reason));
		true
	}
}
fn task_change(reason: &str) -> Option<(&str, &str)> {
	reason.strip_prefix("thread_task:")?.split_once(':')
}

#[cfg(test)]
mod tests {
	use super::*;
	use reinhardt::query::{PostgresQueryBuilder, QueryStatementBuilder};
	#[test]
	fn wait_filter_pages_progress_without_skipping_duties() {
		for count in [32, 33, 65] {
			let mut cursor = 0;
			let mut delivered = Vec::new();
			let mut sizes = Vec::new();
			while cursor < count {
				let mut page = Page::default();
				for g in cursor + 1..=count {
					if !page.accept(g, format!("duty_event:{}", Uuid::from_u128(g as u128))) {
						break;
					}
				}
				let next = page.entries.last().unwrap().0;
				assert!(next > cursor);
				assert_eq!(page.has_more, next < count);
				sizes.push(page.entries.len());
				delivered.extend(page.entries.into_iter().map(|(g, _)| g));
				cursor = next;
			}
			assert_eq!(
				sizes,
				match count {
					32 => vec![32],
					33 => vec![32, 1],
					_ => vec![32, 32, 1],
				}
			);
			assert_eq!(delivered, (1..=count).collect::<Vec<_>>());
		}
	}
	#[test]
	fn wait_filter_cut_precedes_cross_page_coalescing() {
		let mut page = Page::default();
		let task = Uuid::new_v4();
		assert!(page.accept(1, format!("thread_task:{task}:RUNNING")));
		assert!(page.accept(2, format!("context_unreducible:{task}")));
		assert!(page.accept(3, format!("duty_event:{}", Uuid::new_v4())));
		assert!(page.accept(4, format!("thread_task:{task}:FAILED")));
		assert_eq!(
			page.entries.iter().map(|(g, _)| *g).collect::<Vec<_>>(),
			[2, 3, 4]
		);
		for g in 5..=33 {
			assert!(page.accept(g, format!("context_retry_exhausted:{task}")));
		}
		assert!(page.accept(34, format!("thread_task:{task}:COMPLETED")));
		let duty = format!("duty_event:{}", Uuid::new_v4());
		assert!(!page.accept(35, duty.clone()));
		assert_eq!(page.entries.last().unwrap().0, 34);
		let mut next = Page::default();
		assert!(next.accept(35, duty));
		assert!(next.accept(36, format!("thread_task:{task}:FAILED")));
		assert_eq!(next.entries.len(), 2);
	}
	#[test]
	fn a_team_wait_matches_terminal_statuses_and_deliverable_duty_events() {
		let member = Uuid::from_u128(42);
		let sql = |tasks: Vec<Uuid>| {
			matching(Uuid::nil(), 0, &WaitFilter::TeamTasks { tasks })
				.column(Alias::new("generation"))
				.to_string(PostgresQueryBuilder)
		};
		let watched = sql(vec![member]);
		for status in ["COMPLETED", "FAILED", "CANCELLED", "ABANDONED", "BLOCKED"] {
			assert!(
				watched.contains(&format!("thread_task:{member}:{status}")),
				"missing {status} in {watched}"
			);
		}
		assert!(watched.contains("duty_events"), "{watched}");
		assert!(watched.contains("duty_plan_waits"), "{watched}");
		let empty = sql(vec![]);
		assert!(!empty.contains("thread_task:"), "{empty}");
		assert!(empty.contains("duty_events"), "{empty}");
	}
	#[test]
	fn wait_filter_sql_escapes_literal_underscore() {
		let sql = Query::select()
			.expr(Expr::value(1))
			.from(Alias::new("run_inputs"))
			.cond_where(inputs(InputWakeFilter::TeamOrHandoff))
			.to_string(PostgresQueryBuilder);
		assert!(
			sql.contains(r"background\_exit:") || sql.contains(r"background\\_exit:"),
			"{sql}"
		);
		assert!(!sql.contains("team-notice"));
		let reply_sql = Query::select()
			.expr(Expr::value(1))
			.from(Alias::new("run_inputs"))
			.cond_where(inputs(InputWakeFilter::ConductorReply))
			.to_string(PostgresQueryBuilder);
		assert!(
			reply_sql.contains("LIKE 'team-notice:conductor-reply:%'"),
			"{reply_sql}"
		);
		assert!(!reply_sql.contains("NOT LIKE"), "{reply_sql}");
	}
}

#[cfg(test)]
mod postgres {
	use super::*;
	use crate::apps::execution::{
		models::RunInput,
		test_database::{DatabaseFixture, database},
	};
	use crate::database::fixture::PoolFixture as _;
	use aidash_application::ports::{activation::SchedulingScope, execution::ExecutionStore};
	use reinhardt::query::{PostgresQueryBuilder, QueryStatementBuilder};

	#[rstest::rstest]
	#[tokio::test]
	async fn wait_filter_scheduler_and_store_make_monotonic_progress(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let scope = db.tenant("acme").await;
		let store = crate::store::Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://wait-filter").unwrap(),
		)
		.await
		.unwrap();
		let id = crate::tenant_roots::egress_run(&store, "acme").await;
		let mut run =
			crate::database::test_root(async |outside| store.run(outside, &scope, id).await)
				.await
				.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let task = Uuid::new_v4();
		for reason in [
			"duty_event:not-a-uuid".into(),
			format!("duty_event:{}", Uuid::new_v4()),
			format!("thread_task:{task}:RUNNING"),
		] {
			RunInput::request_wake(&mut *tx, id, &reason).await.unwrap();
		}
		let filter = WaitFilter::HandoffTask { task };
		assert!(
			crate::bootstrap::activation_scheduling_scope(&mut *tx, false)
				.next_wait_event(id, 0, &filter)
				.await
				.unwrap()
				.is_none()
		);
		for _ in 0..64 {
			RunInput::request_wake(
				&mut *tx,
				id,
				&format!("context_unreducible:{}", Uuid::new_v4()),
			)
			.await
			.unwrap();
		}
		RunInput::request_wake(&mut *tx, id, &format!("thread_task:{task}:COMPLETED"))
			.await
			.unwrap();
		for _ in 0..58 {
			RunInput::request_wake(
				&mut *tx,
				id,
				&format!("thread_task:{}:CANCELLED", Uuid::new_v4()),
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		let reader = store.for_run(scope.clone());
		// A hand-over still out beside a team is read under the team's filter (#2008).
		let mut mixed = run.recovery.clone();
		mixed.team_wait = true;
		mixed.team_tasks = vec![Uuid::new_v4()];
		mixed.handoff_task = Some(task);
		let team = WaitFilter::from_recovery(&mixed);
		let mut cursor = 0;
		let mut sizes = vec![];
		loop {
			let mut tx = store.pool.begin(&scope).await.unwrap();
			let next = crate::bootstrap::activation_scheduling_scope(&mut *tx, false)
				.next_wait_event(id, cursor, &filter)
				.await
				.unwrap();
			tx.commit().await.unwrap();
			let page = crate::database::test_root(async |outside| {
				reader.wait_events(outside, &run, cursor, &filter).await
			})
			.await
			.unwrap();
			if next.is_none() {
				assert!(page.events.is_empty());
				break;
			}
			assert!(!page.events.is_empty() && page.next_cursor > cursor);
			sizes.push(page.events.len());
			if !page.has_more {
				let terminal = crate::database::test_root(async |outside| {
					reader.wait_events(outside, &run, cursor, &team).await
				})
				.await
				.unwrap();
				assert_eq!(terminal.events.len(), 1);
				assert_eq!(terminal.events[0].task_id, task);
				assert_eq!(terminal.events[0].status, "COMPLETED");
			}
			cursor = page.next_cursor;
			run.recovery.wait_continuation =
				page.has_more.then(|| aidash_domain::WaitContinuation {
					filter: filter.clone(),
					next_cursor: cursor,
					upper_bound_gen: page.upper_bound_gen,
				});
		}
		assert_eq!(sizes, [32, 32, 1]);

		let mut tx = store.pool.begin(&scope).await.unwrap();
		let mut seq = 0;
		for (key, data, wake, wakes_reply) in [
			("background_exit:a", true, false, false),
			("backgroundXexit:b", false, true, false),
			("team-context:c", true, false, false),
			("team-notice:d", true, true, false),
			("team-notice:conductor-reply:r", true, true, true),
			("unrelated", false, true, false),
			("subnode-result:e", true, false, false),
			("node-handoff-question:f", true, true, false),
		] {
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("run_inputs"))
					.columns(
						["tenant", "run_id", "sender", "content", "idempotency_key"]
							.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						"acme".into(),
						id.into(),
						"alice".into(),
						"input".into(),
						key.into(),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await
			.unwrap();
			let ledger = RunInput::for_run(&mut *tx, id)
				.await
				.unwrap()
				.pop()
				.unwrap();
			let projected: aidash_domain::run_input::RunInput = crate::database::query_as(
				&Query::select()
					.columns(
						[
							"seq",
							"sender",
							"content",
							"idempotency_key",
							"message_id",
							"reference_only",
						]
						.map(Alias::new),
					)
					.from(Alias::new("run_inputs"))
					.and_where(Expr::col("run_id").eq(Expr::value(id)))
					.and_where(Expr::col("seq").eq(ledger.seq))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
			for input in [&ledger, &projected] {
				assert_eq!((input.is_data, input.wakes_team()), (data, wake), "{key}");
			}
			let mut scheduler = crate::bootstrap::activation_scheduling_scope(&mut *tx, false);
			assert_eq!(
				scheduler
					.input_after(id, seq, filter.inputs())
					.await
					.unwrap(),
				wake,
				"{key}"
			);
			assert_eq!(
				scheduler
					.input_after(id, seq, InputWakeFilter::ConductorReply)
					.await
					.unwrap(),
				wakes_reply,
				"{key}"
			);
			assert!(
				scheduler
					.input_after(id, seq, InputWakeFilter::Any)
					.await
					.unwrap()
			);
			seq = ledger.seq;
		}
	}
}
