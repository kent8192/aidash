use aidash_server::apps::execution::models::{
	Run,
	states::{RunControl, RunPhase},
};
use aidash_server::database::fixture::PoolFixture as _;
use chrono::Utc;
use rstest::fixture;
use serde_json::json;
use uuid::Uuid;

#[fixture]
pub fn run() -> Run {
	Run {
		node: aidash_domain::nodes::NodeName::derived("acme")
			.as_str()
			.parse()
			.unwrap(),
		id: Uuid::new_v4(),
		tenant: "acme".into(),
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		home_node: "aidash://remote-delivery".into(),
		agent_id: "fixture".into(),
		agent_version: "1.0.0".into(),
		phase: RunPhase::Ready,
		control: RunControl::Active,
		context: json!(aidash_server::context::Context::default()).into(),
		pending: pending(
			aidash_server::domain::RunState::default(),
			Default::default(),
		)
		.into(),
		provider_container: None,
		step: 0,
		revision: 0,
		causes: json!({}).into(),
		lease_owner: None,
		created_at: Utc::now(),
		updated_at: Utc::now(),
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		semantic_retry_cycle: 0,
		pending_human_request_id: None,
		stdio_session: None,
		outside_versions: None,
		wake_kind: "immediate".into(),
		next_wake_at: None,
	}
}

/// Encode complete native state fixtures through the production boundary.
pub fn pending(
	state: aidash_server::domain::RunState,
	recovery: aidash_server::domain::RecoveryState,
) -> serde_json::Value {
	json!({"state_version":1,"data":json!(state)["data"],"recovery":recovery})
}

#[allow(
	dead_code,
	reason = "Shared fixture targets independently use different Run constructors"
)]
pub fn human_pending(request_id: Uuid) -> serde_json::Value {
	use aidash_server::domain::{ReadyState, ResumeState, RunState, WaitingState};
	pending(
		RunState::Waiting(Box::new(WaitingState::Human {
			request_id,
			answer_by: None,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		Default::default(),
	)
}

/// A Run waiting on an approval ADR 0075 leaves outside the local request table:
/// `home` for the human request a Run executing for another Node sent to that
/// Node, otherwise a capability approval record.
#[allow(
	dead_code,
	reason = "Shared fixture targets independently use different Run constructors"
)]
pub fn approval_pending(approval_id: Uuid, home: bool) -> serde_json::Value {
	use aidash_domain::run_state::{ApprovalRef, ToolCallState};
	use aidash_server::domain::{RunState, WaitingState};
	let approval = if home {
		ApprovalRef::Home {
			request_id: approval_id,
			key: "run:0:0".into(),
			call: aidash_server::provider::ToolCall {
				id: "call".into(),
				name: "plugin_0".into(),
				arguments: json!({}),
			},
			expires_at: Utc::now() + chrono::Duration::minutes(15),
		}
	} else {
		ApprovalRef::Capability { approval_id }
	};
	pending(
		RunState::Waiting(Box::new(WaitingState::Approval {
			approval,
			resume: Box::new(ToolCallState::default()),
		})),
		Default::default(),
	)
}

#[allow(
	dead_code,
	reason = "Shared fixture targets independently use different Run helpers"
)]
pub async fn insert_run(pool: &aidash_server::database::native::Pool, run: &Run) -> Run {
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_server::database::lock_order::{LockKey, LockResource, execute_fresh_row};
	use reinhardt::query::{Alias, Expr, Query};

	let enum_text = |value: serde_json::Value| value.as_str().unwrap().to_owned();
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	execute_fresh_row(
		&mut *tx,
		LockResource::TaskExecutions,
		LockKey::Uuid(run.id),
		None,
		|insert| {
			insert
				.columns(
					[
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
						"context",
						"pending",
						"provider_container",
						"step",
						"revision",
						"causes",
						"lease_owner",
						"created_at",
						"updated_at",
						"observed_input_seq",
						"ledger_worker_ready",
						"semantic_retry_cycle",
						"control_revision",
						"control_source",
						"stdio_session",
						"outside_versions",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run.id))
						.expr(Expr::value(run.tenant.clone()))
						.expr(Expr::value(run.task_id))
						.expr(Expr::value(run.thread_id))
						.expr(Expr::value(run.node.clone()))
						.expr(Expr::value(run.home_node.clone()))
						.expr(Expr::value(run.agent_id.clone()))
						.expr(Expr::value(run.agent_version.clone()))
						.expr(Expr::value(enum_text(
							serde_json::to_value(&run.phase).unwrap(),
						)))
						.expr(Expr::value(enum_text(
							serde_json::to_value(&run.control).unwrap(),
						)))
						.expr(Expr::value(run.context.0.clone()))
						.expr(Expr::value(run.pending.0.clone()))
						.expr(Expr::value(
							run.provider_container.as_ref().map(|v| v.0.clone()),
						))
						.expr(Expr::value(run.step))
						.expr(Expr::value(run.revision))
						.expr(Expr::value(run.causes.0.clone()))
						.expr(Expr::value(run.lease_owner))
						.expr(Expr::value(run.created_at))
						.expr(Expr::value(run.updated_at))
						.expr(Expr::value(run.observed_input_seq))
						.expr(Expr::value(run.ledger_worker_ready))
						.expr(Expr::value(run.semantic_retry_cycle))
						.expr(Expr::value(run.control_revision))
						.expr(Expr::value(enum_text(
							serde_json::to_value(&run.control_source).unwrap(),
						)))
						.expr(Expr::value(run.stdio_session.as_ref().map(|v| v.0.clone())))
						.expr(Expr::value(
							run.outside_versions.as_ref().map(|v| v.0.clone()),
						))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run.clone()
}

#[allow(
	dead_code,
	reason = "Shared fixture targets independently use different Run helpers"
)]
pub async fn try_update_run(
	pool: &aidash_server::database::native::Pool,
	run: &Run,
) -> aidash_server::Result<Run> {
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_server::database::lock_order::{
		LockKey, LockMode, LockResource, execute_update_for_mode,
	};
	use reinhardt::query::{Alias, Expr, ExprTrait as _};

	let enum_text = |value: serde_json::Value| value.as_str().unwrap().to_owned();
	let mut tx = pool.begin(&TEST_FIXTURE).await?;
	let result = execute_update_for_mode(
		&mut *tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run.id)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(
					Alias::new("phase"),
					enum_text(serde_json::to_value(&run.phase).unwrap()),
				)
				.value(
					Alias::new("control"),
					enum_text(serde_json::to_value(&run.control).unwrap()),
				)
				.value(Alias::new("context"), run.context.0.clone())
				.value(Alias::new("pending"), run.pending.0.clone())
				.value(
					Alias::new("provider_container"),
					run.provider_container.as_ref().map(|v| v.0.clone()),
				)
				.value(Alias::new("step"), run.step)
				.value(Alias::new("revision"), run.revision)
				.value(Alias::new("causes"), run.causes.0.clone())
				.value(Alias::new("lease_owner"), run.lease_owner)
				.value(Alias::new("updated_at"), run.updated_at)
				.value(Alias::new("observed_input_seq"), run.observed_input_seq)
				.value(Alias::new("ledger_worker_ready"), run.ledger_worker_ready)
				.value(Alias::new("semantic_retry_cycle"), run.semantic_retry_cycle)
				.value(Alias::new("control_revision"), run.control_revision)
				.value(
					Alias::new("control_source"),
					enum_text(serde_json::to_value(&run.control_source).unwrap()),
				)
				.value(
					Alias::new("stdio_session"),
					run.stdio_session.as_ref().map(|v| v.0.clone()),
				)
				.value(
					Alias::new("outside_versions"),
					run.outside_versions.as_ref().map(|v| v.0.clone()),
				)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)));
		},
	)
	.await;
	match result {
		Ok(_) => {
			tx.commit().await?;
			Ok(run.clone())
		}
		Err(error) => {
			let _ = tx.rollback().await;
			Err(error)
		}
	}
}
