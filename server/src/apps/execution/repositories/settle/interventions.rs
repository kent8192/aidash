//! Card-side receipts and admission (ADR 0227 I-3 through I-7).
//! Keep the applied terminal row as a tombstone. The latest open row is
//! also the receipt and remains discoverable for a successor Conductor.
use super::super::interventions;
use super::{CardHead, Store, TenancyScope, native};
use crate::{Error, Result};
use aidash_domain::agent_result::{NoticeText, TeamNotice};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeMap;
use uuid::Uuid;

const REQUESTS: &str = "card_intervention_requests";

pub(super) fn recipient_run(
	card: reinhardt::query::SimpleExpr,
) -> reinhardt::query::SelectStatement {
	Query::select()
		.column("id")
		.from("task_executions")
		.and_where(Expr::col("thread_id").eq(card))
		.and_where(Expr::col("agent_id").eq(aidash_domain::tool::conductor::ID))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "CANCELLED", "FAILED"]))
		.and_where(Expr::col("control").ne("CANCELLED"))
		.order_by("created_at", Order::Desc)
		.order_by("id", Order::Desc)
		.limit(1)
		.to_owned()
}

pub(super) async fn turn(
	store: &Store,
	outside: Option<&mut aidash_application::OutsideTx>,
	scope: &TenancyScope,
	card: Uuid,
) -> Result<()> {
	match outside {
		Some(outside) => {
			store
				.pool
				.scoped_with(outside, scope, async |tx| {
					turn_in(store, tx, scope, card).await
				})
				.await
		}
		None => {
			let mut tx = store.pool.begin(scope).await?;
			turn_in(store, &mut tx, scope, card).await?;
			tx.commit().await
		}
	}
}

async fn turn_in(
	store: &Store,
	tx: &mut native::Transaction,
	scope: &TenancyScope,
	card: Uuid,
) -> Result<()> {
	let Some(tenant) = scope.tenant_name() else {
		return Err(Error::Internal(
			"a settling Card has no Tenant scope".into(),
		));
	};
	crate::authorization::Authorization::load(tx, tenant.as_str()).await?;
	crate::transactions::gate::read_in(tx).await?;
	let open = CardHead::lock_ordered(&mut **tx, card).await?
		&& crate::database::lock_order::scalar_optional::<bool>(
			&mut **tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(card)],
			crate::database::lock_order::LockMode::Share,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.expr(
					Expr::col("closed_at")
						.is_null()
						.and(Expr::col("deleted_at").is_null()),
				)
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(card)))
				.to_owned(),
		)
		.await?
		.unwrap_or(false);
	if open && store.journal_outer_edges_enabled() {
		// Read candidate rows without locking `card_intervention_requests` so
		// `sync_card_interventions_in_tx` acquires `TaskExecutions` (1720) and
		// `SubnodeJournalEvents` (1790) strictly before `CardInterventionRequests` (1820).
		let candidate_rows = native::query(
			&Query::select()
				.columns(["run_id", "intervention_id", "generation", "change_kind"].map(Alias::new))
				.from(REQUESTS)
				.and_where(Expr::col("card_id").eq(Expr::value(card)))
				.and_where(Expr::col("obsolete").eq(false))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		if !candidate_rows.is_empty() {
			let run_ids: Vec<Uuid> = candidate_rows
				.iter()
				.map(|row| row.try_get::<Uuid>("run_id"))
				.collect::<std::result::Result<_, _>>()?;
			let open_summaries = interventions::summaries(&mut **tx, &run_ids).await?;
			let mut transitions = Vec::with_capacity(candidate_rows.len());
			for row in candidate_rows {
				let run_id: Uuid = row.try_get("run_id")?;
				let intervention_id: Uuid = row.try_get("intervention_id")?;
				let generation: i64 = row.try_get("generation")?;
				let change_kind: String = row.try_get("change_kind")?;
				let kind = open_summaries
					.get(&run_id)
					.filter(|s| s.intervention_id == intervention_id)
					.map(|s| s.kind);
				let reason = match kind {
					Some(k) => format!("Intervention {intervention_id} ({k:?})"),
					None => format!("Intervention {intervention_id} ({change_kind})"),
				};
				transitions.push(
					crate::authorization::execution::conductor::work_queues::CardInterventionTransition {
						run_id,
						intervention_id,
						generation,
						kind,
						change_kind,
						reason,
					},
				);
			}
			transitions.sort_by_key(|tr| (tr.run_id, tr.generation, tr.change_kind != "open"));
			crate::authorization::execution::conductor::work_queues::sync_card_interventions_in_tx(
				store,
				&mut **tx,
				card,
				&transitions,
			)
			.await?;
		}
	}
	let rows = crate::database::lock_order::query_all(
		&mut **tx,
		crate::database::lock_order::LockResource::CardInterventionRequests,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.columns(
				[
					"id",
					"run_id",
					"intervention_id",
					"generation",
					"change_kind",
					"delivered_to",
				]
				.map(Alias::new),
			)
			.from(REQUESTS)
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.and_where(Expr::col("obsolete").eq(false))
			.order_by("run_id", Order::Asc)
			.order_by("generation", Order::Desc)
			.order_by("change_kind", Order::Desc)
			.to_owned(),
		None,
		None,
	)
	.await?;
	if rows.is_empty() {
		return Ok(());
	}
	let mut obsolete = Vec::new();
	let mut latest = BTreeMap::new();
	for row in rows {
		let id: Uuid = row.try_get("id")?;
		let run: Uuid = row.try_get("run_id")?;
		let order = (
			row.try_get::<i64>("generation")?,
			row.try_get::<String>("change_kind")? != "open",
		);
		if !open
			|| latest
				.get(&run)
				.is_some_and(|(prior, _, _, _)| *prior >= order)
		{
			obsolete.push(id);
			continue;
		}
		if let Some((_, old, _, _)) = latest.insert(
			run,
			(
				order,
				id,
				row.try_get::<Uuid>("intervention_id")?,
				row.try_get::<Option<Uuid>>("delivered_to")?,
			),
		) {
			obsolete.push(old);
		}
	}
	let recipient = native::query_scalar::<Uuid>(
		&recipient_run(Expr::value(card).into()).to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	let ids = latest.keys().copied().collect::<Vec<_>>();
	let current = interventions::summaries(&mut **tx, &ids).await?;
	let mut batch = Vec::new();
	let mut receipts = Vec::new();
	for (run, ((_, terminal), id, intervention, delivered)) in latest {
		if terminal || (delivered.is_some() && delivered == recipient) {
			continue;
		}
		let Some(summary) = current
			.get(&run)
			.filter(|s| s.intervention_id == intervention)
		else {
			obsolete.push(id);
			continue;
		};
		let (_, route, child) = interventions::route(&mut **tx, run).await?;
		if child && route != Some(card) {
			// A routing hint is not authority. Give the new Card the turn.
			native::query(
				&Query::update()
					.table(REQUESTS)
					.value("card_id", route)
					.value_expr("delivered_to", Expr::cust("NULL"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			continue;
		}
		if !child || recipient == Some(run) {
			obsolete.push(id);
			continue;
		}
		if recipient.is_some() && delivered != recipient {
			batch.push(summary);
			receipts.push(id);
		}
	}
	if !obsolete.is_empty() {
		native::query(
			&Query::update()
				.table(REQUESTS)
				.value("obsolete", true)
				.value_expr("delivered_to", Expr::cust("NULL"))
				.and_where(Expr::col("id").is_in(obsolete.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	if let Some(recipient) = recipient
		&& !batch.is_empty()
	{
		// Reserve the FK parent before inbox admission. Any conflict rolls the
		// entire turn back, including provisional receipts.
		crate::apps::execution::models::RunInput::reserve_recipient(
			&mut **tx,
			recipient,
			crate::database::lock_order::LockMode::KeyShare,
		)
		.await?;
		crate::apps::identity::models::AuthorizationRunRead::lock_source_in(
			&mut **tx, recipient, card,
		)
		.await?;
		native::query(
			&Query::update()
				.table(REQUESTS)
				.value("delivered_to", recipient)
				.and_where(Expr::col("id").is_in(receipts.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		let key = format!(
			"team-notice:intervention:{recipient}:{}",
			batch[0].intervention_id
		);
		let content: [NoticeText; 2] = [
			TeamNotice::InterventionsOpen.into(),
			NoticeText::records(serde_json::to_string(&batch)?),
		];
		crate::authorization::execution::conductor::work_queues::deliver_notice_in(
			store, &mut **tx, recipient, &content, key, None, None,
		)
		.await?;
	}
	Ok(())
}
