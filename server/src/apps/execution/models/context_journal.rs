//! Append-only Context Journal entries and pre-I/O Compaction Attempts.
use crate::database::native::Transaction;
use aidash_domain::context::lifecycle::JournalState;
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Durable high-water mark and retention metadata. Deleting events never deletes this row.
#[model(app_label = "execution", table_name = "run_context_journals")]
#[derive(Serialize, Deserialize)]
pub struct RunContextJournal {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub journal_state: String,
	#[field(field_type = "text")]
	pub extraction_outcome: String,
	#[field]
	pub last_seq: i64,
	#[field(null = true)]
	pub closed_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub grace_until: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub hard_ttl_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub archived_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub archive_location: Option<String>,
	#[field(field_type = "text", null = true)]
	pub archive_digest: Option<String>,
	#[field(null = true)]
	pub archive_bytes: Option<i64>,
	#[field(null = true)]
	pub expired_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub erased_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub provider_activity_summary: Option<Json<Value>>,
	#[field(null = true)]
	pub maintenance_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub archive_failures: Option<i32>,
	#[field(null = true)]
	pub purge_pending: Option<bool>,
	#[field(null = true)]
	pub erasure_pending: Option<bool>,
}

/// One original Context Journal event; `runs.context` may later truncate it.
#[model(app_label = "execution", table_name = "run_context_events")]
#[derive(Serialize, Deserialize)]
pub struct RunContextEvent {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true)]
	pub seq: i64,
	/// `appended` or `imported` from a projection saved before the journal.
	#[field(field_type = "text")]
	pub origin: String,
	#[field]
	pub event: Json<Value>,
	#[field(field_type = "text")]
	pub digest: String,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}

/// A Compaction Attempt recorded before provider I/O; open while `outcome` is null.
#[model(app_label = "execution", table_name = "context_compaction_attempts")]
#[derive(Serialize, Deserialize)]
pub struct ContextCompactionAttempt {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "context_compaction_attempt_run",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field(field_type = "text")]
	pub stage: String,
	/// NULL is historical unknown. False proves no durable provider dispatch;
	/// true is committed atomically with the Summary Usage Record before I/O.
	#[field(null = true)]
	pub provider_dispatched: Option<bool>,
	#[field(field_type = "text")]
	pub policy_version: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[field]
	pub source_from_seq: i64,
	#[field]
	pub source_through_seq: i64,
	#[field]
	pub base_revision: i64,
	#[field]
	pub observed_input_seq: i64,
	#[field]
	pub before_tokens: i64,
	#[field(field_type = "text", null = true)]
	pub outcome: Option<String>,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field(field_type = "text", null = true)]
	pub candidate_digest: Option<String>,
	#[field(null = true)]
	pub after_tokens: Option<i64>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub settled_at: Option<DateTime<Utc>>,
}

impl RunContextJournal {
	/// Whether the content of the Run was erased. An erasure that starts later
	/// waits until this transaction ends, and then finds what it wrote.
	pub(crate) async fn erased(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		run: Uuid,
	) -> crate::Result<bool> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		use reinhardt::db::orm::Model;
		use reinhardt::query::{Expr, ExprTrait, Query};
		let row = lock_order::late::query_optional(
			tx,
			LockResource::RunContextJournals,
			vec![LockKey::Uuid(run)],
			LockMode::KeyShare,
			// orm-query-exception: `lock_order` adds the row lock to this query
			Query::select()
				.column("journal_state")
				.from(Self::table_name())
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?;
		Ok(match row {
			Some(row) => row.try_get::<JournalState>("journal_state")? == JournalState::Erased,
			None => false,
		})
	}

	/// Keep the state stable until the caller has finished reading raw events.
	pub(crate) async fn require_events(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		run: Uuid,
		lock: crate::database::lock_order::LockMode,
	) -> crate::Result<i64> {
		use crate::database::lock_order::{self, LockKey, LockResource};
		use reinhardt::db::orm::Model;
		use reinhardt::query::{Expr, ExprTrait, Query};
		let row = lock_order::late::query_one(
			tx,
			LockResource::RunContextJournals,
			vec![LockKey::Uuid(run)],
			lock,
			Query::select()
				.columns(["journal_state", "last_seq"])
				.from(Self::table_name())
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?;
		let state: JournalState = row.try_get("journal_state")?;
		if state.expired() {
			return Err(crate::Error::JournalExpired);
		}
		if state == JournalState::Archived {
			return Err(crate::Error::Unavailable("journal_archived".into()));
		}
		row.try_get("last_seq")
	}
}

/// A single Run detail scope owns this row and the transaction that locked it.
/// Rolling a savepoint back invalidates the evidence of the SHARE lock.
pub(crate) struct LockedJournal {
	run: Uuid,
	epoch: u64,
	state: JournalState,
	pub(crate) kept_notice: bool,
}

impl LockedJournal {
	pub(crate) async fn read(tx: &mut Transaction, run: Uuid) -> crate::Result<Option<Self>> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		use reinhardt::db::orm::Model;
		use reinhardt::query::{Expr, ExprTrait, Query};
		let Some(row) = lock_order::late::query_optional(
			&mut **tx,
			LockResource::RunContextJournals,
			vec![LockKey::Uuid(run)],
			LockMode::Share,
			// orm-query-exception: Lock the journal while inspecting its state and saved notice.
			Query::select()
				.columns(["journal_state", "provider_activity_summary"])
				.from(RunContextJournal::table_name())
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?
		else {
			return Ok(None);
		};
		Ok(Some(Self {
			run,
			epoch: tx.lock_epoch(),
			state: row.try_get("journal_state")?,
			kept_notice: row
				.try_get::<Option<Value>>("provider_activity_summary")?
				.is_some_and(|summary| summary["memory_notice_received"] == true),
		}))
	}

	pub(crate) fn current(&self, tx: &Transaction, run: Uuid) -> bool {
		self.run == run && self.epoch == tx.lock_epoch()
	}

	pub(crate) fn removed_state(&self) -> Option<JournalState> {
		(!matches!(self.state, JournalState::Active | JournalState::Closed)).then_some(self.state)
	}
}

impl RunContextEvent {
	/// Provider activity stays inspectable after compaction removes its projection.
	pub(crate) async fn provider_activity_page(
		tx: &mut Transaction,
		journal: Option<&LockedJournal>,
		run: Uuid,
		offset: u64,
	) -> crate::Result<Vec<aidash_domain::tool::provider_tools::Activity>> {
		use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
		use reinhardt::query::{
			Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		if !journal.is_some_and(|row| row.current(tx, run) && row.removed_state().is_none()) {
			RunContextJournal::require_events(
				&mut **tx,
				run,
				crate::database::lock_order::LockMode::Share,
			)
			.await?;
		}
		let (sql, values) = Query::select()
			.columns([Alias::new("seq"), Alias::new("event")])
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(json_text(Expr::col("event"), "kind").eq(Expr::value("assistant")))
			.and_where(json_field(Expr::col("event"), "provider_activity").is_not_null())
			.order_by(Alias::new("seq"), Order::Desc)
			.offset(offset)
			.limit(100)
			.build(PostgresQueryBuilder);
		tx.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| {
				let row = QueryRow::from_backend_row(row).data;
				let seq = row["seq"].as_u64().ok_or_else(|| {
					crate::Error::Invalid("invalid Context Journal sequence".into())
				})?;
				let event: aidash_domain::context::ContextEvent =
					serde_json::from_value(row["event"].clone())?;
				let aidash_domain::context::ContextEvent::Assistant {
					epoch,
					provider_activity,
					..
				} = event
				else {
					return Err(crate::Error::Invalid(
						"unexpected Provider activity event".into(),
					));
				};
				Ok(aidash_domain::tool::provider_tools::Activity::inspect(
					seq,
					epoch,
					provider_activity,
				))
			})
			.collect()
	}
}

/// `json -> key`.
pub(crate) fn json_field(json: reinhardt::query::Expr, key: &str) -> reinhardt::query::SimpleExpr {
	json.binary(
		reinhardt::query::types::BinOper::PgOperator(
			reinhardt::query::types::PgBinOper::JsonGetByIndex,
		),
		reinhardt::query::Expr::value(key),
	)
}

/// `json ->> key`.
pub(crate) fn json_text(json: reinhardt::query::Expr, key: &str) -> reinhardt::query::SimpleExpr {
	json.binary(
		reinhardt::query::types::BinOper::PgOperator(
			reinhardt::query::types::PgBinOper::JsonGetAsText,
		),
		reinhardt::query::Expr::value(key),
	)
}
