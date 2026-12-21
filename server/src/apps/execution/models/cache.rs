//! Prompt-free evidence follows its owning Run or independent Model Call.
use chrono::{DateTime, Utc};
use reinhardt::db::{associations::ForeignKeyField, orm::Json};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "cache_diagnostics")]
#[derive(Serialize, Deserialize)]
pub struct CacheDiagnostic {
	#[field(primary_key = true, field_type = "uuid")]
	pub attempt_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub model_call_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub body: Json<serde_json::Value>,
}

#[model(app_label = "execution", table_name = "cache_daily")]
#[derive(Serialize, Deserialize)]
pub struct CacheDaily {
	#[field(primary_key = true, field_type = "uuid")]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "cache_daily_task_executions_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict,
		null = true
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field(null = true)]
	pub model_call_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub model_id: String,
	#[field(field_type = "text")]
	pub model_version: String,
	#[field(field_type = "text")]
	pub purpose: String,
	#[field]
	pub body: Json<serde_json::Value>,
}

/// The Usage Record's physical lane also controls interrupted-attempt
/// recovery. MCP sampling uses the worker lease (main lane) but is a Model
/// Call for reporting. Do not change dispatch, settlement or lease recovery.
pub(in crate::apps::execution) fn cache_purpose() -> reinhardt::query::SimpleExpr {
	use reinhardt::query::{Expr, ExprTrait};
	Expr::case()
		.when(
			Expr::col(("u", "purpose"))
				.eq(Expr::value("main"))
				.and(Expr::col(("u", "model_call_id")).is_not_null()),
			Expr::value("auxiliary"),
		)
		.else_result(Expr::col(("u", "purpose")))
		.into()
}
