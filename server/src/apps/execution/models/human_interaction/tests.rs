use super::*;
use crate::apps::execution::models::{
	Run,
	states::{ControlSource, RunControl, RunPhase},
};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::store::{Store, ThreadInsert};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::coordination::team::TeamToolRefusal;
use aidash_domain::{
	NewTask, ReadyState, RecoveryState, ResumeState, RunState, WaitingState,
	context::{Context, ContextEvent},
	run_state::{decode, encode},
};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::{Alias, Expr, ExprTrait};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

fn new_task(title: &str) -> NewTask {
	NewTask {
		task_model: None,
		title: title.into(),
		description: "Work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	}
}

fn local_run_record(
	store: &Store,
	thread_id: Uuid,
	task_id: Uuid,
	state: &RunState,
	recovery: &RecoveryState,
	context: &Context,
) -> Run {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let phase = match state {
		RunState::Ready(_) => RunPhase::Ready,
		RunState::Thinking(_) => RunPhase::Thinking,
		RunState::ToolCall(_) => RunPhase::ToolCall,
		RunState::Waiting(_) => RunPhase::Waiting,
		RunState::Completed(_) => RunPhase::Completed,
		RunState::Failed(_) => RunPhase::Failed,
		RunState::Cancelled(_) => RunPhase::Cancelled,
	};
	Run {
		id: Uuid::new_v4(),
		tenant: "acme".into(),
		task_id,
		thread_id,
		node: node.to_string(),
		home_node: store.deployment.node(node).to_string(),
		agent_id: "fixture".into(),
		agent_version: "1.0.0".into(),
		phase,
		control: RunControl::Active,
		context: serde_json::to_value(context).unwrap().into(),
		pending: encode(state, recovery).unwrap().into(),
		provider_container: None,
		step: 0,
		revision: 0,
		causes: serde_json::json!({}).into(),
		lease_owner: None,
		created_at: Utc::now(),
		updated_at: Utc::now(),
		observed_input_seq: 0,
		ledger_worker_ready: true,
		semantic_retry_cycle: 0,
		control_revision: 0,
		control_source: ControlSource::default(),
		pending_human_request_id: None,
		stdio_session: None,
		outside_versions: None,
		wake_kind: "immediate".into(),
		next_wake_at: None,
	}
}

async fn insert_run(store: &Store, scope: &TenancyScope, run: &Run) -> Run {
	let mut tx = store
		.pool
		.begin(scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	Run::objects()
		.insert_with_executor(tx.as_mut(), run)
		.await
		.unwrap();
	let saved = load_run(tx.as_mut(), run.id).await;
	tx.commit().await.unwrap();
	saved
}

async fn load_run(tx: &mut dyn TransactionExecutor, id: Uuid) -> Run {
	Run::objects()
		.filter(Run::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.unwrap()
		.pop()
		.unwrap()
}

async fn load_request(tx: &mut dyn TransactionExecutor, id: Uuid) -> HumanRequest {
	HumanRequest::objects()
		.filter(HumanRequest::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.unwrap()
		.pop()
		.unwrap()
}

async fn setup_store(database: DatabaseFixture) -> (DatabaseFixture, Store, TenancyScope) {
	let database = database;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://human-handover").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	(database, store, scope)
}

#[rstest]
#[case("QUESTION", false)]
#[case("INFORMATION_REQUEST", false)]
#[case("QUESTION", true)]
#[tokio::test]
async fn pending_information_questions_transfer_with_identity_and_deadline(
	#[case] kind: &str,
	#[case] second: bool,
	#[future] database: DatabaseFixture,
) {
	let (_database, store, scope) = setup_store(database.await).await;
	let thread_a = store
		.create_thread(&scope, "alice", "Source")
		.await
		.unwrap();
	let thread_b = store
		.create_thread(&scope, "alice", "Target")
		.await
		.unwrap();
	let task_a = store
		.create_task(&scope, thread_a.id, &new_task("Source task"), "alice", None)
		.await
		.unwrap();
	let task_b = store
		.create_task(&scope, thread_b.id, &new_task("Target task"), "alice", None)
		.await
		.unwrap();

	let from_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread_a.id,
			task_a.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;
	let parked_recovery = RecoveryState {
		team_wait: true,
		..Default::default()
	};
	let to_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread_b.id,
			task_b.id,
			&RunState::Waiting(Box::new(WaitingState::TaskWait {
				wake_at: Utc::now() + Duration::hours(1),
				cursor: 0,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			&parked_recovery,
			&Context::default(),
		),
	)
	.await;

	let deadline = Utc::now() + Duration::minutes(30);
	let (q1, q2) = {
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let (q1, _) = HumanRequest::admit(
			tx.as_mut(),
			thread_a.id,
			from_run.id,
			kind,
			"Which chapter format?",
			"q1-key",
			None,
		)
		.await
		.unwrap();
		let q2 = if second {
			let (q2, _) = HumanRequest::admit(
				tx.as_mut(),
				thread_a.id,
				from_run.id,
				"INFORMATION_REQUEST",
				"Supply customer constraints",
				"q2-key",
				None,
			)
			.await
			.unwrap();
			Some(q2)
		} else {
			None
		};
		let waiting = RunState::Waiting(Box::new(WaitingState::Human {
			request_id: q1.id,
			answer_by: Some(deadline),
			resume: ResumeState::Thinking(Default::default()),
		}));
		let encoded_waiting = encode(&waiting, &RecoveryState::default()).unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(from_run.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(Alias::new("phase"), Expr::value("WAITING"))
					.value_expr(Alias::new("pending"), Expr::value(encoded_waiting))
					.and_where(Expr::col("id").eq(Expr::value(from_run.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(q1, q2)
	};

	{
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		if let Some(other) = q2 {
			assert!(matches!(
				HumanRequest::transfer_questions(tx.as_mut(), from_run.id, to_run.id).await,
				Err(Error::ToolRefused(refusal))
					if refusal == TeamToolRefusal::SimultaneousQuestions.refused()
			));
			for id in [q1.id, other.id] {
				assert_eq!(load_request(tx.as_mut(), id).await.run_id(), from_run.id);
			}
			assert_eq!(
				load_run(tx.as_mut(), from_run.id)
					.await
					.pending_human_request_id,
				Some(q1.id)
			);
			assert_eq!(
				load_run(tx.as_mut(), to_run.id)
					.await
					.pending_human_request_id,
				None
			);
			return;
		}
		HumanRequest::transfer_questions(tx.as_mut(), from_run.id, to_run.id)
			.await
			.unwrap();
		// Idempotent repeat inside the same handoff leaves the transferred state intact.
		HumanRequest::transfer_questions(tx.as_mut(), from_run.id, to_run.id)
			.await
			.unwrap();
		HumanRequest::close_for_run(tx.as_mut(), from_run.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	let (saved_q1, saved_from, saved_to) = {
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let sq1 = load_request(tx.as_mut(), q1.id).await;

		let sf = load_run(tx.as_mut(), from_run.id).await;
		let st = load_run(tx.as_mut(), to_run.id).await;
		tx.commit().await.unwrap();
		(sq1, sf, st)
	};

	assert_eq!(saved_q1.id, q1.id);
	assert_eq!(saved_q1.request_key, "q1-key");
	assert_eq!(saved_q1.created_at, q1.created_at);
	assert_eq!(saved_q1.run_id(), to_run.id);
	assert_eq!(saved_q1.thread_id, thread_b.id);
	assert!(saved_q1.response.is_none());

	assert_eq!(saved_from.pending_human_request_id, None);
	assert_eq!(saved_to.pending_human_request_id, Some(q1.id));
	let (to_state, to_recovery) =
		decode(aidash_domain::RunPhase::Waiting, saved_to.pending.0).unwrap();
	assert!(!to_recovery.team_wait);
	assert!(matches!(
		to_state,
		RunState::Waiting(wait) if matches!(
			wait.as_ref(),
			WaitingState::Human { request_id, answer_by, .. }
				if *request_id == q1.id && *answer_by == Some(deadline)
		)
	));

	let answered = store
		.answer(&scope, q1.id, json!({"answer": "Markdown"}))
		.await
		.unwrap();
	assert_eq!(answered.run_id, to_run.id);
	assert_eq!(answered.response, Some(json!({"answer": "Markdown"})));
}

#[rstest]
#[tokio::test]
async fn addressed_participant_question_keeps_conducted_card_thread_across_members(
	#[future] database: DatabaseFixture,
) {
	let (_database, store, scope) = setup_store(database.await).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let card = store.create_thread(&scope, "alice", "Card").await.unwrap();
	let (member_a, member_b) = {
		let mut tx = store.pool.begin(&scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(card.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("conducted"), true)
					.and_where(Expr::col("id").eq(Expr::value(card.id)));
			},
		)
		.await
		.unwrap();
		let space = crate::apps::workspaces::repositories::scratch::default_space_id(
			&mut *tx,
			"acme",
			node.as_str(),
		)
		.await
		.unwrap();
		let member_a = store
			.create_thread_in(
				&mut tx,
				ThreadInsert {
					card_thread_id: Some(card.id),
					id: Uuid::new_v4(),
					tenant: "acme",
					node: &node,
					title: "Member A",
					scratch_space_id: space,
					created_by: "alice",
					completion_review: None,
				},
			)
			.await
			.unwrap();
		let member_b = store
			.create_thread_in(
				&mut tx,
				ThreadInsert {
					card_thread_id: Some(card.id),
					id: Uuid::new_v4(),
					tenant: "acme",
					node: &node,
					title: "Member B",
					scratch_space_id: space,
					created_by: "alice",
					completion_review: None,
				},
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(member_a, member_b)
	};
	let task_a = store
		.create_task(&scope, member_a.id, &new_task("Task A"), "alice", None)
		.await
		.unwrap();
	let task_b = store
		.create_task(&scope, member_b.id, &new_task("Task B"), "alice", None)
		.await
		.unwrap();
	let from_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			member_a.id,
			task_a.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;
	let to_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			member_b.id,
			task_b.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;

	let mut tx = store
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let (addressed, _) = HumanRequest::admit(
		tx.as_mut(),
		card.id,
		from_run.id,
		"QUESTION",
		"Review chapter 3?",
		"addressed-q",
		Some("bob"),
	)
	.await
	.unwrap();
	HumanRequest::transfer_questions(tx.as_mut(), from_run.id, to_run.id)
		.await
		.unwrap();
	let saved = load_request(tx.as_mut(), addressed.id).await;
	tx.commit().await.unwrap();

	assert_eq!(saved.run_id(), to_run.id);
	assert_eq!(saved.thread_id, card.id);
	assert_eq!(saved.participant_recipient.as_deref(), Some("bob"));
}

#[rstest]
#[tokio::test]
async fn in_flight_answer_transfers_once_while_earlier_consumed_answer_stays_on_source(
	#[future] database: DatabaseFixture,
) {
	let (_database, store, scope) = setup_store(database.await).await;
	let thread = store.create_thread(&scope, "alice", "Flow").await.unwrap();
	let task_a = store
		.create_task(&scope, thread.id, &new_task("Earlier"), "alice", None)
		.await
		.unwrap();
	let task_b = store
		.create_task(&scope, thread.id, &new_task("Successor"), "alice", None)
		.await
		.unwrap();

	let mut from_context = Context::default();
	from_context.push(ContextEvent::Human {
		request: "Earlier question?".into(),
		request_kind: "QUESTION".into(),
		response: json!({"answer": "v1"}),
	});
	let from_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task_a.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&from_context,
		),
	)
	.await;
	let to_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task_b.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;

	let (q_old, q_inflight) = {
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let (q_old, _) = HumanRequest::admit(
			tx.as_mut(),
			thread.id,
			from_run.id,
			"QUESTION",
			"Earlier question?",
			"old-q",
			None,
		)
		.await
		.unwrap();
		HumanRequest::record_answer(
			tx.as_mut(),
			q_old.id,
			json!({"answer": "v1"}),
			"alice",
			Some(thread.id),
		)
		.await
		.unwrap();
		let (q_inflight, _) = HumanRequest::admit(
			tx.as_mut(),
			thread.id,
			from_run.id,
			"QUESTION",
			"In-flight question?",
			"inflight-q",
			None,
		)
		.await
		.unwrap();
		let waiting = RunState::Waiting(Box::new(WaitingState::Human {
			request_id: q_inflight.id,
			answer_by: None,
			resume: ResumeState::Thinking(Default::default()),
		}));
		let encoded_waiting = encode(&waiting, &RecoveryState::default()).unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(from_run.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(Alias::new("phase"), Expr::value("WAITING"))
					.value_expr(Alias::new("pending"), Expr::value(encoded_waiting))
					.and_where(Expr::col("id").eq(Expr::value(from_run.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(q_old, q_inflight)
	};

	// Answer arrives during preparation before commit-time handoff.
	store
		.answer(&scope, q_inflight.id, json!({"answer": "v2"}))
		.await
		.unwrap();

	{
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		HumanRequest::transfer_questions(tx.as_mut(), from_run.id, to_run.id)
			.await
			.unwrap();
		HumanRequest::close_for_run(tx.as_mut(), from_run.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	let (saved_old, saved_inflight, saved_to) = {
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let so = load_request(tx.as_mut(), q_old.id).await;
		let si = load_request(tx.as_mut(), q_inflight.id).await;
		let st = load_run(tx.as_mut(), to_run.id).await;
		tx.commit().await.unwrap();
		(so, si, st)
	};

	assert_eq!(saved_old.run_id(), from_run.id);
	assert_eq!(
		saved_old.response.as_ref().map(|r| &r.0),
		Some(&json!({"answer": "v1"}))
	);

	assert_eq!(saved_inflight.run_id(), to_run.id);
	assert_eq!(
		saved_inflight.response.as_ref().map(|r| &r.0),
		Some(&json!({"answer": "v2"}))
	);
	assert_eq!(saved_to.pending_human_request_id, Some(q_inflight.id));
	assert_eq!(saved_to.phase, RunPhase::Waiting);
}

#[rstest]
#[tokio::test]
async fn non_question_requests_never_transfer_and_close_when_source_ends(
	#[future] database: DatabaseFixture,
) {
	let (_database, store, scope) = setup_store(database.await).await;
	let thread = store.create_thread(&scope, "alice", "Kinds").await.unwrap();
	let task_a = store
		.create_task(&scope, thread.id, &new_task("Source"), "alice", None)
		.await
		.unwrap();
	let task_b = store
		.create_task(&scope, thread.id, &new_task("Target"), "alice", None)
		.await
		.unwrap();
	let from_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task_a.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;
	let to_run = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task_b.id,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;

	let non_transferable = [
		"APPROVAL_REQUIRED",
		"CONFIRMATION",
		"MCP_ELICITATION",
		"MCP_CONNECTION",
		aidash_domain::setting_requests::KIND,
		aidash_domain::browser::HANDOVER_REQUEST_KIND,
		aidash_domain::external_agent::SIGN_IN_REQUEST_KIND,
	];

	let mut stayed = Vec::new();
	let question = {
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		for kind in non_transferable {
			let (req, _) = HumanRequest::admit(
				tx.as_mut(),
				thread.id,
				from_run.id,
				kind,
				"Action required",
				&format!("non-transfer-{kind}"),
				None,
			)
			.await
			.unwrap();
			stayed.push(req.id);
		}
		let (q, _) = HumanRequest::admit(
			tx.as_mut(),
			thread.id,
			from_run.id,
			"QUESTION",
			"Clarify goal?",
			"transfer-q",
			None,
		)
		.await
		.unwrap();
		HumanRequest::transfer_questions(tx.as_mut(), from_run.id, to_run.id)
			.await
			.unwrap();
		HumanRequest::close_for_run(tx.as_mut(), from_run.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		q
	};

	let mut tx = store
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let transferred = load_request(tx.as_mut(), question.id).await;
	assert_eq!(transferred.run_id(), to_run.id);
	assert!(transferred.response.is_none());

	for id in stayed {
		let row = load_request(tx.as_mut(), id).await;
		assert_eq!(
			row.run_id(),
			from_run.id,
			"{:?} must not transfer",
			row.kind
		);
		assert_eq!(row.answered_by.as_deref(), Some("system"));
		assert_eq!(
			row.response.as_ref().map(|r| &r.0),
			Some(&json!({"answered": false, "reason": "run_ended"}))
		);
	}
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn transfer_rejects_remote_and_cancelled_runs_without_mutating_requests(
	#[future] database: DatabaseFixture,
) {
	let (_database, store, scope) = setup_store(database.await).await;
	let thread = store
		.create_thread(&scope, "alice", "Guards")
		.await
		.unwrap();
	// A home Node admits one execution per Task. Each case exercises
	// a distinct Run on the same Card.
	let task = async |title: &str| {
		store
			.create_task(&scope, thread.id, &new_task(title), "alice", None)
			.await
			.unwrap()
			.id
	};

	let local_from = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task("Local source").await,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;
	let remote_context = Context {
		binding_snapshot: Some(Box::new(
			serde_json::from_value(json!({
				"schema_version": 1,
				"agent": {"registry_deployment": "aidash://remote", "id": "fixture", "version": "1.0.0"},
				"remote": true,
				"bindings": [],
				"definitions": []
			}))
			.unwrap(),
		)),
		..Default::default()
	};
	let remote_to = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task("Remote target").await,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&remote_context,
		),
	)
	.await;
	let mut cancelled_to = local_run_record(
		&store,
		thread.id,
		task("Cancelled target").await,
		&RunState::Ready(ReadyState {}),
		&RecoveryState::default(),
		&Context::default(),
	);
	cancelled_to.control = RunControl::Cancelled;
	let cancelled_to = insert_run(&store, &scope, &cancelled_to).await;

	let mut cancelled_from = local_run_record(
		&store,
		thread.id,
		task("Cancelled source").await,
		&RunState::Ready(ReadyState {}),
		&RecoveryState::default(),
		&Context::default(),
	);
	cancelled_from.control = RunControl::Cancelled;
	let cancelled_from = insert_run(&store, &scope, &cancelled_from).await;
	let active_to = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task("Active target").await,
			&RunState::Ready(ReadyState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;

	let q = {
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let (q, _) = HumanRequest::admit(
			tx.as_mut(),
			thread.id,
			local_from.id,
			"QUESTION",
			"Keep local?",
			"remote-guard-q",
			None,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		q
	};

	{
		let mut tx = store
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		assert!(
			matches!(&HumanRequest::transfer_questions(tx.as_mut(), local_from.id, remote_to.id).await, Err(error) if error.is_forbidden())
		);
		assert!(matches!(
			HumanRequest::transfer_questions(tx.as_mut(), local_from.id, cancelled_to.id).await,
			Err(crate::Error::Conflict(_))
		));
		assert!(matches!(
			HumanRequest::transfer_questions(tx.as_mut(), cancelled_from.id, active_to.id).await,
			Err(crate::Error::Conflict(_))
		));
		let still_on_from = load_request(tx.as_mut(), q.id).await;
		assert_eq!(still_on_from.run_id(), local_from.id);
		tx.commit().await.unwrap();
	}

	let completed_from = insert_run(
		&store,
		&scope,
		&local_run_record(
			&store,
			thread.id,
			task("Completed source").await,
			&RunState::Completed(aidash_domain::TerminalState {}),
			&RecoveryState::default(),
			&Context::default(),
		),
	)
	.await;
	let mut tx = store
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	HumanRequest::transfer_questions(tx.as_mut(), completed_from.id, active_to.id)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}
