//! A busy recipient must roll back the entire queue notification, including earlier recipients.
use super::{
	Message, RunInput, Store, migrate::deliver_carried_text, notify_run_caused, relay_run_text,
};
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::agent_result::{NoticeText, render_texts};
use aidash_domain::{
	NewTask, Thread,
	nodes::DeploymentId,
	run_input::TEAM_NOTICE_PREFIX,
	run_state::{ReadyState, RunState, encode},
};

fn ready() -> [NoticeText; 1] {
	[NoticeText::agent("ready")]
}
use reinhardt::db::orm::Model;
use reinhardt::query::{Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde_json::json;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

async fn receiver(store: &Store, scope: &TenancyScope, thread: &Thread, agent: &str) -> Uuid {
	let input = NewTask {
		title: agent.to_owned(),
		description: "Receive a queue notice".into(),
		goal: None,
		task_model: None,
		requirements: json!({}),
		dependencies: Vec::new(),
		parent_id: None,
	};
	let task = store
		.create_task(scope, thread.id, &input, "alice", None)
		.await
		.unwrap();
	let run = Uuid::new_v4();
	let pending = encode(&RunState::Ready(ReadyState::default()), &Default::default()).unwrap();
	store
		.pool
		.scoped(scope, async move |tx| {
			crate::database::lock_order::execute_fresh_row(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				crate::database::lock_order::LockKey::Uuid(run),
				None,
				|insert| {
					insert
						.columns([
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"control",
							"pending",
						])
						.values_panic([
							Expr::value(run),
							Expr::value("acme"),
							Expr::value(task.id),
							Expr::value(thread.id),
							Expr::value(thread.node.as_str()),
							Expr::value(format!("{}/{}", store.deployment, thread.node)),
							Expr::value(agent),
							Expr::value("1"),
							Expr::value("READY"),
							Expr::value("ACTIVE"),
							Expr::value(pending),
						]);
				},
			)
			.await?;
			Ok(())
		})
		.await
		.unwrap();
	run
}

#[rstest::rstest]
#[tokio::test]
async fn queue_notice_yields_to_a_busy_receiver_and_retries_once_per_key(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://queue-lock").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Work Queue")
		.await
		.unwrap();
	let first = receiver(&store, &scope, &thread, "first").await;
	let busy = receiver(&store, &scope, &thread, "second").await;
	let key = |run| format!("{TEAM_NOTICE_PREFIX}{run}:wq:pages:1");
	let mut holder = store.pool.begin(&scope).await.unwrap();
	RunInput::locked_run(&mut *holder, busy).await.unwrap();

	// Exercise the receiver both before the first message and after its event.
	for earlier in [false, true] {
		let mut tx = store.pool.begin(&scope).await.unwrap();
		if earlier {
			notify_run_caused(&store, &mut tx, first, &ready(), key(first), None)
				.await
				.unwrap();
		}
		tx.savepoint("delivery").await.unwrap();
		let error = timeout(
			Duration::from_secs(5),
			notify_run_caused(&store, &mut tx, busy, &ready(), key(busy), None),
		)
		.await
		.expect("queue waited for a busy Run")
		.unwrap_err();
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"{error:?}"
		);
		tx.rollback_to_savepoint("delivery").await.unwrap();
		tx.rollback().await.unwrap();
	}

	let mut check = store.pool.begin(&scope).await.unwrap();
	for id in [first, busy] {
		assert!(RunInput::for_run(&mut *check, id).await.unwrap().is_empty());
		assert!(
			Message::objects()
				.filter(Message::field_idempotency_key().eq(Some(key(id))))
				.all_with_executor(&mut *check)
				.await
				.unwrap()
				.is_empty()
		);
	}
	check.commit().await.unwrap();
	holder.rollback().await.unwrap();

	// Retrying and then redelivering the same keys leaves one visible input per Run.
	for _ in 0..2 {
		let mut tx = store.pool.begin(&scope).await.unwrap();
		for id in [first, busy] {
			notify_run_caused(&store, &mut tx, id, &ready(), key(id), None)
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();
	}
	let mut check = store.pool.begin(&scope).await.unwrap();
	for id in [first, busy] {
		let inputs = RunInput::for_run(&mut *check, id).await.unwrap();
		assert_eq!(inputs.len(), 1);
		assert_eq!(inputs[0].idempotency_key, key(id));
		assert_eq!(inputs[0].content, render_texts(&ready()));
		assert!(inputs[0].message_id.is_some() && inputs[0].wakes_team());
	}
	check.commit().await.unwrap();
}

/// #1847, #1906: a Run's worker holds its Run row through a step. A sender
/// waits only for the Run's inbox head, so a team notice and a member's
/// result both reach a Run whose row is held, without waiting for it. Runs
/// created before the input ledger (the fixture above) still need the row
/// once to mark them ledger-ready, and are refused instead of waiting.
#[rstest::rstest]
#[tokio::test]
async fn a_ready_receiver_takes_notices_and_member_results_while_its_row_is_held(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://queue-lock").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Work Queue")
		.await
		.unwrap();
	let creator = receiver(&store, &scope, &thread, "collect").await;
	let member = receiver(&store, &scope, &thread, "review").await;
	let mut tx = store.pool.begin(&scope).await.unwrap();
	{
		use reinhardt::query::{Alias, ExprTrait as _};
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::SortedIds::new([creator, member])
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("ledger_worker_ready"), true)
					.and_where(Expr::col("id").is_in([Expr::value(creator), Expr::value(member)]));
			},
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	let member =
		crate::database::test_root(async |outside| store.run(outside, &scope, member).await)
			.await
			.unwrap()
			.metadata();
	let mut holder = store.pool.begin(&scope).await.unwrap();
	RunInput::locked_run(&mut *holder, creator).await.unwrap();

	let notice = format!("{TEAM_NOTICE_PREFIX}{creator}:wq:pages:1");
	let mut tx = store.pool.begin(&scope).await.unwrap();
	timeout(Duration::from_secs(5), async {
		notify_run_caused(
			&store,
			&mut tx,
			creator,
			&[aidash_domain::agent_result::NoticeText::agent("ready")],
			notice.clone(),
			None,
		)
		.await
		.unwrap();
		store
			.accept_member_message_in(&mut *tx, creator, &member, "Reviewed.", "result-1", 1 << 20)
			.await
			.unwrap();
	})
	.await
	.expect("a sender waited for the receiver's Run row");
	tx.commit().await.unwrap();
	holder.rollback().await.unwrap();

	let mut check = store.pool.begin(&scope).await.unwrap();
	let inputs = RunInput::for_run(&mut *check, creator).await.unwrap();
	assert_eq!(inputs.len(), 2, "{inputs:?}");
	assert!(inputs.iter().any(|input| input.idempotency_key == notice));
	assert!(inputs.iter().any(|input| input.content == "Reviewed."));
	check.commit().await.unwrap();
}

/// ADR 0221: a text one Run wrote reaches another as a message of its
/// producer, whether the host relays a Topology Request to a Conductor under
/// an older contract or a Migration carries a reply to a successor. Each text
/// stays its own message, and an ended receiver gets none.
#[rstest::rstest]
#[tokio::test]
async fn a_relayed_text_keeps_the_run_that_wrote_it(#[future] database: DatabaseFixture) {
	use aidash_domain::topology::work_queue::execution::CarriedText;
	let db = database.await;
	db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://queue-lock").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Work Queue")
		.await
		.unwrap();
	let conductor = receiver(&store, &scope, &thread, "conductor").await;
	let participant = receiver(&store, &scope, &thread, "reader").await;
	let successor = receiver(&store, &scope, &thread, "successor").await;
	let next = receiver(&store, &scope, &thread, "next").await;
	let ended = receiver(&store, &scope, &thread, "ended").await;
	let mut tx = store.pool.begin(&scope).await.unwrap();
	crate::database::lock_order::execute_update_for(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(ended)],
		false,
		|update| {
			update
				.value("control", "CANCELLED")
				.value_expr(
					reinhardt::query::Alias::new("control_source"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
				)
				.value_expr(
					reinhardt::query::Alias::new("control_revision"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
				)
				.and_where(Expr::col("id").eq(Expr::value(ended)));
		},
	)
	.await
	.unwrap();
	for to in [conductor, ended] {
		relay_run_text(
			&store,
			&mut tx,
			to,
			&[NoticeText::agent("Topology Request: a wider review.")],
			format!("{TEAM_NOTICE_PREFIX}wq-topo-req:{to}"),
			participant,
			None,
		)
		.await
		.unwrap();
	}
	let carried = |id: &str, producer, text: &str| CarriedText {
		id: id.into(),
		producer: Some(producer),
		text: NoticeText::agent(text),
	};
	let texts = [
		carried("asked:1", participant, "Which format?"),
		carried("reply:1", conductor, "Use Markdown."),
	];
	// A retry leaves one message per text, and the next Run of the seat gets
	// its own: the first may have ended before it read them.
	for text in texts.iter().chain(&texts) {
		for to in [successor, next] {
			deliver_carried_text(&store, &mut tx, to, text, None)
				.await
				.unwrap();
		}
	}
	let mut producers = Vec::new();
	for to in [conductor, successor, next, ended] {
		for input in RunInput::for_run(&mut *tx, to).await.unwrap() {
			let producer = crate::database::native::query_scalar::<Option<Uuid>>(
				&Query::select()
					.column("producer_run_id")
					.from("authorization_publications")
					.and_where(Expr::col("resource_kind").eq("message"))
					.and_where(Expr::col("resource_id").eq(Expr::value(input.message_id.unwrap())))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut *tx)
			.await
			.unwrap();
			producers.push((to, input.content, producer));
		}
	}
	tx.rollback().await.unwrap();
	// Agents wrote these, so they are delivered marked as quoted (ADR 0258).
	let quoted = |text: &str| aidash_domain::agent_result::NoticeText::agent(text).render();
	assert_eq!(
		producers,
		[
			(
				conductor,
				quoted("Topology Request: a wider review."),
				Some(participant)
			),
			(successor, quoted("Which format?"), Some(participant)),
			(successor, quoted("Use Markdown."), Some(conductor)),
			(next, quoted("Which format?"), Some(participant)),
			(next, quoted("Use Markdown."), Some(conductor)),
		]
	);
}

#[rstest::rstest]
#[case::creator(true)]
#[case::subnode(false)]
#[tokio::test]
async fn queue_locks_yield_to_the_creator_or_a_writable_thread(
	#[future] database: DatabaseFixture,
	#[case] hold_creator: bool,
) {
	use crate::apps::{
		execution::{models::subnodes::SubnodeRecord, repositories::subnodes::require_writable},
		identity::repositories::subnodes::lock_for_queue,
	};
	use aidash_domain::{
		registry::EntityRef,
		subnodes::{State, Subnode, SubnodeId},
	};
	let db = database.await;
	db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://queue-lock").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let root = store
		.create_thread(&scope, "alice", "Work Queue")
		.await
		.unwrap();
	let thread = store
		.create_thread(&scope, "alice", "Subnode")
		.await
		.unwrap();
	let creator = receiver(&store, &scope, &root, "leader").await;
	let run = crate::database::test_root(async |outside| store.run(outside, &scope, creator).await)
		.await
		.unwrap();
	let subnode = Subnode {
		id: SubnodeId(Uuid::new_v4()),
		tenant: "acme".into(),
		node: format!("{}/{}", store.deployment, root.node),
		creator_run_id: creator,
		creator_task_id: run.task_id,
		// Only a Conductor's Subnode may have no leader.
		creator_agent: EntityRef {
			id: aidash_domain::tool::conductor::ID.into(),
			version: "1".into(),
		},
		leader: None,
		members: vec![],
		allowance: Default::default(),
		thread_id: thread.id,
		title: None,
		state: State::Active,
		created_at: chrono::Utc::now(),
		ended_at: None,
		ended_reason: None,
	};
	let mut seed = store.pool.begin(&scope).await.unwrap();
	SubnodeRecord::insert_active(&mut *seed, &subnode, "queue-lock", "queue-lock")
		.await
		.unwrap();
	// A handoff creates the Subnode, claims a seat's Task under `Share`, then
	// dispatches a queue, all in one transaction.
	{
		use crate::database::lock_order::{LockKey, LockMode, LockResource, scalar_one};
		scalar_one::<Uuid>(
			&mut *seed,
			LockResource::Subnodes,
			vec![LockKey::Uuid(subnode.id.0)],
			LockMode::Share,
			None,
			Query::select()
				.column("id")
				.from("subnodes")
				.and_where(Expr::col("id").eq(Expr::value(subnode.id.0)))
				.to_owned(),
		)
		.await
		.unwrap();
	}
	let created = lock_for_queue(&mut *seed, "acme", subnode.id)
		.await
		.unwrap();
	assert_eq!(created.title, None);
	assert_eq!(created.leader, None);
	assert_eq!(created.state, State::Active);
	seed.commit().await.unwrap();

	let mut holder = store.pool.begin(&scope).await.unwrap();
	if hold_creator {
		RunInput::locked_run(&mut *holder, creator).await.unwrap();
	} else {
		// The Tool holds exactly this SHARE lock during placement (#1746).
		require_writable(&mut *holder, thread.id).await.unwrap();
	}
	let mut dispatch = store.pool.begin(&scope).await.unwrap();
	let error = timeout(
		Duration::from_secs(5),
		lock_for_queue(&mut *dispatch, "acme", subnode.id),
	)
	.await
	.expect("dispatch waited on its caller")
	.unwrap_err();
	assert!(
		error.has_database_code("55P03") && error.is_transient_database(),
		"{error:?}"
	);
	dispatch.rollback().await.unwrap();
	holder.rollback().await.unwrap();

	let mut retry = store.pool.begin(&scope).await.unwrap();
	let locked = lock_for_queue(&mut *retry, "acme", subnode.id)
		.await
		.unwrap();
	assert_eq!(locked.creator_run_id, creator);
	assert_eq!(locked.thread_id, thread.id);
	retry.commit().await.unwrap();
}
