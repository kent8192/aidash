//! Persistent human_requests records.

use crate::Result;
use crate::apps::execution::services::states::HumanRequestKind;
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

impl HumanRequest {
	/// What a person answered about the lost outcome of the tool call `key`, with
	/// the Run that asked: the call's own Run while it still waited, or a Run on
	/// `card` whose prompt holds `question`. An answer the host wrote, such as a
	/// passed deadline or the end of the Run, settles nothing.
	pub(crate) async fn settled_outcome(
		tx: &mut dyn TransactionExecutor,
		card: uuid::Uuid,
		key: &str,
		question: &str,
	) -> Result<Option<(uuid::Uuid, Value)>> {
		crate::database::native::query_as(
			&Query::select()
				.columns(["run_id", "response"].map(Alias::new))
				.from(Alias::new("human_requests"))
				.and_where(Expr::col("response").is_not_null())
				.and_where(Expr::col("answered_by").is_not_null())
				.and_where(Expr::col("answered_by").ne(Expr::value("system")))
				.cond_where(
					Condition::any()
						.add(Expr::col("request_key").eq(Expr::value(format!("{key}:reconcile"))))
						.add(
							Condition::all()
								.add(Expr::col("thread_id").eq(Expr::value(card)))
								.add(Expr::cust_with_values(
									"strpos(prompt, ?) > 0",
									[Expr::value(question)],
								)),
						),
				)
				.order_by(Alias::new("created_at"), Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["run_id", "response"])
		.fetch_optional(tx)
		.await
	}
}
