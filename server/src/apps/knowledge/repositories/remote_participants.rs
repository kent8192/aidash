//! A foreign generated Agent receives a fresh Home logical identity, without copying a template's units.
use super::{access::Lease, bank_settings, native_memory, units};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_domain::{memory::Bank, registry::EntityRef, semantic::remote::NativeOrigin};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde_json::json;

pub(crate) fn participant_id(template: &Bank, origin: &NativeOrigin) -> Result<uuid::Uuid> {
	crate::semantic::native_memory::request_id(
		origin.intent_id,
		&serde_json::to_string(
			&json!({"purpose":"generated-home-logical-agent","home":template.home,"tenant":template.tenant,"thread":template.thread,"template":template.participant,"executor":origin.node_id}),
		)?,
	)
}

pub(crate) async fn issue(
	lease: &mut Lease<'_>,
	template: &Bank,
	agent: &EntityRef,
	provider: &EntityRef,
	origin: &NativeOrigin,
) -> Result<Bank> {
	let id = participant_id(template, origin)?;
	let mut bank = template.clone();
	bank.participant = Some(id);
	let existing = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?;
	if existing.is_none() {
		let principal = lease.saved()?["subject"]
			.as_str()
			.ok_or(Error::Forbidden)?
			.to_owned();
		let inserted = lock_order::execute_checked_insert_for(
			lease.tx().as_mut(),
			LockResource::MemoryParticipants,
			LockKey::Uuid(id),
			|insert| {
				insert
					.columns(
						[
							"id",
							"home",
							"tenant",
							"thread_id",
							"principal",
							"agent_id",
							"agent_version",
							"revision",
							"deleted",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(id))
							.expr(Expr::value(&bank.home))
							.expr(Expr::value(&bank.tenant))
							.expr(Expr::value(bank.thread))
							.expr(Expr::value(principal))
							.expr(Expr::value(&agent.id))
							.expr(Expr::value(&agent.version))
							.expr(Expr::value(1_i64))
							.expr(Expr::value(false))
							.to_owned(),
					)
					.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned());
			},
		)
		.await?;
		// The new identity is taken before the template's, whichever is smaller:
		// `lock_selection` holds a smaller template already. A refusal here rolls
		// the insertion back.
		units::authorize(lease, template, "memory.participant.create").await?;
		if inserted == 1 {
			native_memory::bank_id(lease, &bank, true).await?;
			bank_settings::ensure(lease, &bank, provider).await?;
		}
	}
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_participants"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	let row = lock_order::query_one(
		lease.tx().as_mut(),
		LockResource::MemoryParticipants,
		vec![LockKey::Uuid(id)],
		LockMode::Share,
		None,
		query,
	)
	.await?;
	if row.try_get::<bool>("deleted")?
		|| row.try_get::<String>("home")? != bank.home
		|| row.try_get::<String>("tenant")? != bank.tenant
		|| row.try_get::<uuid::Uuid>("thread_id")? != bank.thread
		|| row.try_get::<String>("agent_id")? != agent.id
		|| row.try_get::<String>("agent_version")? != agent.version
	{
		return Err(Error::Conflict("generated Home participant changed".into()));
	}
	Ok(bank)
}
