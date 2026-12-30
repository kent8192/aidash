//! Participant state, visibility barriers, and rollback-only mutation validation.
use super::{AtomicHistory, AtomicParticipant};
use crate::apps::federation::transactions::services::states::AtomicParticipantPhase;
use crate::database::native::{Open, Pool, Transaction};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::transactions::share::Share;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, OrmExecutor};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use serde_json::json;
use uuid::Uuid;

impl AtomicParticipant {
	/// Participant records are cross-node transaction plumbing, which is
	/// Deployment-wide. The same transaction applies the manifest's mutations,
	/// which reach Tenant-owned rows such as `authorization_execution`.
	pub(crate) async fn begin<'o>(
		outside: &'o mut aidash_application::OutsideTx,
		db: &Pool,
	) -> Result<Open<'o, Transaction>> {
		db.begin_serializable_with(
			outside,
			&TenancyScope::Deployment(DeploymentScopeReason::AtomicParticipant),
		)
		.await
	}

	/// It ranks before the visibility lock, which its holder may have to queue
	/// for. A reservation asks for it under the caller's authority, which ranks
	/// later, and is refused instead of waiting (ADR 0256).
	pub(crate) async fn lock(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<Option<Self>> {
		use crate::database::lock_order::{LockKey, LockMode, LockResource, late_in};
		let keys = vec![LockKey::Uuid(id)];
		let behavior = late_in(&mut *tx, LockResource::AtomicParticipants, &keys).await?;
		crate::database::lock_order::queries::query_optional_model(
			tx,
			LockResource::AtomicParticipants,
			keys,
			LockMode::Update,
			behavior,
			Query::select()
				.expr(Expr::asterisk())
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await
	}

	pub(crate) async fn insert(
		tx: &mut dyn TransactionExecutor,
		share: &Share,
		phase: AtomicParticipantPhase,
	) -> Result<Self> {
		// A participant stores only its own share (ADR 0151).
		let row = Self::build()
			.id(share.id)
			.coordinator(&share.coordinator)
			.digest(share.digest()?)
			.manifest(json!(share).into())
			.phase(phase)
			.finish();
		Ok(Self::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(FrameworkError::from)?)
	}

	pub(crate) async fn transition(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		next: AtomicParticipantPhase,
	) -> Result<Self> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("phase"), Expr::value(next.as_str()))
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		AtomicHistory::append(
			tx,
			id,
			"participant",
			aidash_domain::transactions::coordination::ParticipantPhase::from(next).into(),
			"durable participant transition",
		)
		.await?;
		Self::lock(tx, id)
			.await?
			.ok_or_else(|| Error::NotFound("participant".into()))
	}

	pub(crate) async fn pending<E: OrmExecutor>(db: &mut E) -> Result<Vec<Self>> {
		Ok(Self::objects()
			.filter(Self::field_phase().is_in([
				AtomicParticipantPhase::Reserved,
				AtomicParticipantPhase::Prepared,
				AtomicParticipantPhase::Applied,
			]))
			.order_by(&["updated_at", "id"])
			.limit(32)
			.all_with_db(db)
			.await?)
	}

	/// Session-local context allows only this participant through its held gate.
	pub(crate) async fn mutation_context(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		let (sql, values) = Query::select()
			.expr(SimpleExpr::FunctionCall(
				"set_config".into_iden(),
				vec![
					Expr::value("aidash.atomic_transaction").into(),
					Expr::value(id.to_string()).into(),
					Expr::value(true).into(),
				],
			))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}
