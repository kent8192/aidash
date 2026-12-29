//! Atomic local handover of human information requests between Runs (ADR 0213).
use crate::apps::execution::models::{
	HumanRequest, Run,
	states::{HumanRequestKind, RunControl, RunPhase},
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, SortedIds};
use crate::{Error, Result};
use aidash_application::capabilities::approvals::answer_for_model;
use aidash_domain::coordination::team::TeamToolRefusal;
use aidash_domain::human_requests::HumanRequestState;
use aidash_domain::{
	ReadyState, ResumeState, RunState, WaitingState,
	context::{Context, ContextEvent},
	run_state::{decode, encode},
};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::HashSet;
use uuid::Uuid;

pub(super) async fn transfer_questions(
	tx: &mut dyn TransactionExecutor,
	from_run: Uuid,
	to_run: Uuid,
) -> Result<()> {
	let runs = lock_runs(tx, from_run, to_run).await?;
	let from = runs
		.iter()
		.find(|run| run.id == from_run)
		.ok_or_else(|| Error::NotFound("run".into()))?;
	let to = runs
		.iter()
		.find(|run| run.id == to_run)
		.ok_or_else(|| Error::NotFound("run".into()))?;

	if from.tenant != to.tenant {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if is_remote_run(from)
		|| is_remote_run(to)
		|| has_remote_admission(tx, &[from_run, to_run]).await?
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	if to.control == RunControl::Cancelled || is_terminal(&to.phase) {
		return Err(Error::Conflict("run has ended".into()));
	}
	if from.control == RunControl::Cancelled || from.phase == RunPhase::Cancelled {
		return Err(Error::Conflict("run has ended".into()));
	}
	if from_run == to_run || is_terminal(&from.phase) {
		return Ok(());
	}

	let rows = {
		let mut query = Query::select();
		query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new(HumanRequest::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(from.tenant.clone())))
			.and_where(Expr::col("run_id").eq(Expr::value(from_run)))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Asc)
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc);
		lock_order::late::query_all(
			tx,
			LockResource::HumanRequests,
			vec![LockKey::Uuid(from_run)],
			LockMode::Update,
			query,
			Some("id"),
		)
		.await?
		.into_iter()
		.map(|row| {
			Ok(serde_json::from_value::<HumanRequest>(
				QueryRow::from_backend_row(row.into_inner()).data,
			)?)
		})
		.collect::<Result<Vec<_>>>()?
	};
	if rows.is_empty() {
		return Ok(());
	}

	let from_decoded = decode(domain_phase(&from.phase), from.pending.0.clone()).ok();
	let from_waiting = from_decoded.as_ref().and_then(|(state, recovery)| {
		let RunState::Waiting(wait) = state else {
			return None;
		};
		let WaitingState::Human {
			request_id,
			answer_by,
			resume,
		} = wait.as_ref()
		else {
			return None;
		};
		Some((*request_id, *answer_by, resume.clone(), recovery.clone()))
	});
	let from_pending_id = from
		.pending_human_request_id
		.or_else(|| from_waiting.as_ref().map(|(id, ..)| *id));
	let from_context = serde_json::from_value::<Context>(from.context.0.clone()).ok();

	let transferable = select_transferable(&rows, from_pending_id, from_context.as_ref());
	if transferable.is_empty() {
		return Ok(());
	}
	// A Run has a single durable Human wait. Do not retarget rows if
	// their answers would have no consumer on the new Run.
	let [question] = transferable.as_slice() else {
		return Err(Error::ToolRefused(
			TeamToolRefusal::SimultaneousQuestions.refused(),
		));
	};
	let (to_state, mut to_recovery) = decode(domain_phase(&to.phase), to.pending.0.clone())?;
	if to.pending_human_request_id.is_some()
		|| to.lease_owner.is_some()
		|| !can_adopt_human_wait(to.step, &to_state, &to_recovery)
	{
		return Err(Error::ToolRefused(
			TeamToolRefusal::NoSuccessorForAnswer.refused(),
		));
	}
	let request_id = question.id;
	let answer_by = from_waiting
		.as_ref()
		.filter(|(id, ..)| *id == request_id)
		.and_then(|(_, deadline, ..)| *deadline);
	let transferred_ids: HashSet<Uuid> = transferable.iter().map(|row| row.id).collect();

	// Release `task_executions_human_request_ref` on `from_run` before moving `run_id`.
	if from_pending_id.is_some_and(|id| transferred_ids.contains(&id)) {
		let (resume, recovery) = match &from_waiting {
			Some((_, _, resume, recovery)) => (resume.clone(), recovery.clone()),
			None => (
				ResumeState::Ready(ReadyState {}),
				from_decoded
					.as_ref()
					.map(|(_, recovery)| recovery.clone())
					.unwrap_or_default(),
			),
		};
		let released = RunState::Waiting(Box::new(WaitingState::Timer {
			wake_at: Utc::now(),
			resume,
		}));
		let pending = encode(&released, &recovery)?;
		Run::worker_context(tx).await?;
		lock_order::execute_update_for_mode(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(from_run)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(Alias::new("pending"), Expr::value(pending))
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col("id").eq(Expr::value(from_run)));
			},
		)
		.await?;
	}

	let needs_card_lookup = transferable
		.iter()
		.any(|row| row.participant_recipient.is_some());
	let to_card = if needs_card_lookup {
		conducted_card(tx, &to.tenant, to.thread_id).await?
	} else {
		None
	};

	for row in &transferable {
		let transfer = HumanRequestState::read(
			row.response.as_ref().map(|r| &r.0),
			row.answered_by.as_deref(),
		)
		.transfer(to_run)
		.ok_or_else(|| Error::Conflict("human request closed during handoff".into()))?;
		let next_thread = target_thread(row, to.thread_id, to_card);
		let (sql, values) = Query::update()
			.table(Alias::new(HumanRequest::table_name()))
			.value_expr(Alias::new("run_id"), Expr::value(transfer.run))
			.value_expr(Alias::new("thread_id"), Expr::value(next_thread))
			.and_where(Expr::col("id").eq(Expr::value(row.id)))
			.and_where(Expr::col("run_id").eq(Expr::value(from_run)))
			.build(PostgresQueryBuilder);
		let updated = tx.execute(&sql, convert_values(values)).await?;
		if updated.rows_affected != 1 {
			return Err(Error::Conflict(
				"human request changed concurrently during handoff".into(),
			));
		}
	}

	to_recovery.team_wait = false;
	let waiting = RunState::Waiting(Box::new(WaitingState::Human {
		request_id,
		answer_by,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	let pending = encode(&waiting, &to_recovery)?;
	Run::worker_context(tx).await?;
	lock_order::execute_update_for_mode(
		tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(to_run)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(Alias::new("phase"), Expr::value("WAITING"))
				.value_expr(Alias::new("pending"), Expr::value(pending))
				.value_expr(
					Alias::new("revision"),
					Expr::col("revision").add(Expr::value(1_i64)),
				)
				.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(to_run)));
		},
	)
	.await?;

	Ok(())
}

/// A team migration already holds both Runs, or finds the receiver only after
/// later rows. The mode is the one it holds: a held lock never gets stronger
/// (ADR 0256).
async fn lock_runs(
	tx: &mut dyn TransactionExecutor,
	from_run: Uuid,
	to_run: Uuid,
) -> Result<Vec<Run>> {
	let ids: SortedIds<Uuid> = [from_run, to_run].into_iter().collect();
	let mut query = Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(Run::table_name()))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc);
	lock_order::late::query_all(
		tx,
		LockResource::TaskExecutions,
		ids.iter().copied().map(LockKey::Uuid).collect(),
		LockMode::NoKeyUpdate,
		query,
		Some("id"),
	)
	.await?
	.into_iter()
	.map(|row| {
		Ok(serde_json::from_value::<Run>(
			QueryRow::from_backend_row(row.into_inner()).data,
		)?)
	})
	.collect()
}

fn is_remote_run(run: &Run) -> bool {
	run.context
		.0
		.pointer("/binding_snapshot/remote")
		.and_then(Value::as_bool)
		== Some(true)
}

async fn has_remote_admission(tx: &mut dyn TransactionExecutor, ids: &[Uuid]) -> Result<bool> {
	let (sql, values) = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("authorization_remote_admissions"))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.limit(1)
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_optional(&sql, convert_values(values))
		.await?
		.is_some())
}

fn is_terminal(phase: &RunPhase) -> bool {
	matches!(
		phase,
		RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
	)
}

fn is_information_question(kind: &HumanRequestKind) -> bool {
	matches!(
		kind,
		HumanRequestKind::Question | HumanRequestKind::InformationRequest
	)
}

fn kind_name(kind: &HumanRequestKind) -> &'static str {
	match kind {
		HumanRequestKind::Question => "QUESTION",
		HumanRequestKind::ApprovalRequired => "APPROVAL_REQUIRED",
		HumanRequestKind::Confirmation => "CONFIRMATION",
		HumanRequestKind::InformationRequest => "INFORMATION_REQUEST",
		HumanRequestKind::McpElicitation => "MCP_ELICITATION",
		HumanRequestKind::McpConnection => "MCP_CONNECTION",
		HumanRequestKind::SettingRequest => aidash_domain::setting_requests::KIND,
		HumanRequestKind::BrowserHandover => aidash_domain::browser::HANDOVER_REQUEST_KIND,
		HumanRequestKind::ExternalAgentSignIn => {
			aidash_domain::external_agent::SIGN_IN_REQUEST_KIND
		}
	}
}

fn select_transferable<'a>(
	rows: &'a [HumanRequest],
	from_pending_id: Option<Uuid>,
	from_context: Option<&Context>,
) -> Vec<&'a HumanRequest> {
	let mut consumed: Vec<(&str, &str, &Value)> = from_context
		.map(|ctx| {
			ctx.events()
				.filter_map(|event| match event {
					ContextEvent::Human {
						request_kind,
						request,
						response,
					} => Some((request_kind.as_str(), request.as_str(), response)),
					_ => None,
				})
				.collect()
		})
		.unwrap_or_default();

	let mut selected = Vec::new();
	for row in rows {
		if !is_information_question(&row.kind) {
			continue;
		}
		let Some(resp) = &row.response else {
			selected.push(row);
			continue;
		};
		if HumanRequestState::read(Some(&resp.0), row.answered_by.as_deref())
			== HumanRequestState::Closed
		{
			continue;
		}
		if from_pending_id == Some(row.id) {
			selected.push(row);
			continue;
		}
		let kind = kind_name(&row.kind);
		let model_resp = answer_for_model(resp.0.clone());
		if let Some(index) = consumed.iter().position(|(k, p, r)| {
			*k == kind && *p == row.prompt && (**r == resp.0 || **r == model_resp)
		}) {
			consumed.remove(index);
			continue;
		}
		selected.push(row);
	}
	selected
}

async fn conducted_card(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread_id: Uuid,
) -> Result<Option<(Uuid, bool)>> {
	let (sql, values) = Query::select()
		.columns(["card_thread_id", "conducted"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("id").eq(Expr::value(thread_id)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(None);
	};
	let data = QueryRow::from_backend_row(row).data;
	let card_id: Option<Uuid> = serde_json::from_value(data["card_thread_id"].clone())?;
	let Some(card_id) = card_id else {
		let conducted = data["conducted"].as_bool().unwrap_or(false);
		return Ok(conducted.then_some((thread_id, true)));
	};
	let (sql, values) = Query::select()
		.column(Alias::new("conducted"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("id").eq(Expr::value(card_id)))
		.build(PostgresQueryBuilder);
	let Some(card_row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(None);
	};
	let card_data = QueryRow::from_backend_row(card_row).data;
	let card_conducted = card_data["conducted"].as_bool().unwrap_or(false);
	Ok(Some((card_id, card_conducted)))
}

fn target_thread(row: &HumanRequest, to_thread: Uuid, to_card: Option<(Uuid, bool)>) -> Uuid {
	if row.participant_recipient.is_none() {
		return to_thread;
	}
	if to_thread == row.thread_id {
		return row.thread_id;
	}
	match to_card {
		Some((card_id, true)) if card_id == row.thread_id => row.thread_id,
		Some((card_id, true)) => card_id,
		_ => to_thread,
	}
}

fn can_adopt_human_wait(
	step: i32,
	state: &RunState,
	recovery: &aidash_domain::RecoveryState,
) -> bool {
	// A seat parked on its Conductor Request keeps that gate: a human wait
	// adopted over it would let the Run resume without the reply (ADR 0240 §2).
	if recovery.conductor_request.is_some() {
		return false;
	}
	matches!(state, RunState::Ready(_))
		|| (step == 0
			&& recovery.team_wait
			&& matches!(
				state,
				RunState::Waiting(wait)
					if matches!(
						wait.as_ref(),
						WaitingState::TaskWait {
							cursor: 0,
							resume: ResumeState::Ready(_),
							..
						}
					)
			))
}

fn domain_phase(phase: &RunPhase) -> aidash_domain::RunPhase {
	match phase {
		RunPhase::Ready => aidash_domain::RunPhase::Ready,
		RunPhase::Thinking => aidash_domain::RunPhase::Thinking,
		RunPhase::ToolCall => aidash_domain::RunPhase::ToolCall,
		RunPhase::Waiting => aidash_domain::RunPhase::Waiting,
		RunPhase::Completed => aidash_domain::RunPhase::Completed,
		RunPhase::Failed => aidash_domain::RunPhase::Failed,
		RunPhase::Cancelled => aidash_domain::RunPhase::Cancelled,
	}
}
