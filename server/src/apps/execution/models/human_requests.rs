//! Persistent human_requests records.

use crate::Result;
use crate::apps::execution::services::states::HumanRequestKind;
use aidash_domain::lost_call::{ConfirmedOutcome, LostCallAnswer};
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Json;
use reinhardt::model;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Marks the request key of a question about a tool call whose answer was
/// lost. The call's own key comes before it.
const LOST_CALL: &str = ":reconcile";

#[model(app_label = "execution", table_name = "human_requests")]
#[derive(Serialize, Deserialize)]
pub struct HumanRequest {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub thread_id: uuid::Uuid,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "human_requests_run_id_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field(field_type = "text", max_length = 64)]
	pub kind: HumanRequestKind,
	#[field(field_type = "text")]
	pub prompt: String,
	#[field(null = true)]
	pub response: Option<Json<Value>>,
	#[field(field_type = "text")]
	pub request_key: String,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(field_type = "text", null = true)]
	pub answered_by: Option<String>,
	#[field(field_type = "text", null = true)]
	pub participant_recipient: Option<String>,
}

/// One question to a person about a tool call whose answer was lost.
#[derive(Debug, Clone)]
pub(crate) struct LostCallQuestion {
	pub key: String,
	/// The Run that asked.
	pub asked_by: uuid::Uuid,
	pub response: Option<Value>,
	answered_by: Option<String>,
	/// Asked by the call's own Run, which takes the call's result.
	own: bool,
}

impl LostCallQuestion {
	/// The outcome a person confirmed. An answer the host wrote, such as a
	/// passed deadline or the end of the Run, confirms nothing, nor does a
	/// person who does not know.
	pub(crate) fn confirmed(&self) -> Option<ConfirmedOutcome> {
		if self.answered_by.as_deref().is_none_or(|by| by == "system") {
			return None;
		}
		let response = self.response.as_ref()?;
		if self.own {
			ConfirmedOutcome::from_result(response)
		} else {
			LostCallAnswer::read(response)?.confirmed()
		}
	}
}

impl HumanRequest {
	/// The request key of the question about tool call `call` that the
	/// Conductor's own call `asking` opened. The host makes both keys, so only
	/// such a question carries it.
	pub(crate) fn lost_call_key(call: &str, asking: &str) -> String {
		format!("{call}{LOST_CALL}:{asking}")
	}

	/// Every question about the lost outcome of tool call `call`, oldest first:
	/// its own Run's while it still waited, and the Conductor's later ones.
	pub(crate) async fn about_lost_call(
		tx: &mut dyn TransactionExecutor,
		call: &str,
	) -> Result<Vec<LostCallQuestion>> {
		let own = format!("{call}{LOST_CALL}");
		let rows: Vec<(String, uuid::Uuid, Option<Value>, Option<String>)> =
			crate::database::native::query_as(
				&Query::select()
					.columns(["request_key", "run_id", "response", "answered_by"].map(Alias::new))
					.from(Alias::new("human_requests"))
					.cond_where(
						Condition::any()
							.add(Expr::col("request_key").eq(Expr::value(own.clone())))
							.add(Expr::cust_with_values(
								"starts_with(request_key, ?)",
								[Expr::value(Self::lost_call_key(call, ""))],
							)),
					)
					.order_by(Alias::new("created_at"), Order::Asc)
					.order_by(Alias::new("id"), Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["request_key", "run_id", "response", "answered_by"])
			.fetch_all(tx)
			.await?;
		Ok(rows
			.into_iter()
			.map(|(key, asked_by, response, answered_by)| LostCallQuestion {
				own: key == own,
				key,
				asked_by,
				response,
				answered_by,
			})
			.collect())
	}

	/// The outcome a person confirmed for tool call `call`, with the Run that
	/// asked for it.
	pub(crate) async fn confirmed_outcome(
		tx: &mut dyn TransactionExecutor,
		call: &str,
	) -> Result<Option<(uuid::Uuid, ConfirmedOutcome)>> {
		Ok(Self::about_lost_call(tx, call)
			.await?
			.into_iter()
			.find_map(|question| Some((question.asked_by, question.confirmed()?))))
	}

	/// Whether request `id` asks what became of a lost call of another Run, so
	/// its answer has to follow the answer format.
	pub(crate) async fn asks_lost_call(
		tx: &mut dyn TransactionExecutor,
		id: uuid::Uuid,
	) -> Result<bool> {
		Ok(crate::database::native::query_scalar::<uuid::Uuid>(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("human_requests"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::cust_with_values(
					"strpos(request_key, ?) > 0",
					[Expr::value(format!("{LOST_CALL}:"))],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?
		.is_some())
	}
}
