//! Persistent conversations records.

use crate::apps::workspaces::services::states::ConversationTargetKind;
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use reinhardt::query::{Expr, ExprTrait, SimpleExpr};
use serde::{Deserialize, Serialize};

#[model(app_label = "workspaces", table_name = "conversations")]
#[derive(Serialize, Deserialize)]
pub struct Conversation {
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "conversations_scratch_space_fkey",
		db_index = false,
		on_update = Restrict
	)]
	pub scratch_space: ForeignKeyField<crate::apps::workspaces::models::ScratchSpace>,
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "conversations_thread_id_fkey",
		db_index = false
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(field_type = "text")]
	pub target: String,
	#[field(field_type = "text", max_length = 64)]
	pub target_kind: ConversationTargetKind,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub created_by: String,
}

impl Conversation {
	/// Archived conversations can still carry a retired target after migration 0091.
	pub(crate) fn current_target(column: Expr) -> SimpleExpr {
		use aidash_domain::threads::ThreadTargetKind::{Agent, Node};
		column.is_in([Agent.as_str(), Node.as_str()])
	}
}

impl crate::database::Record for Conversation {
	fn decode(row: &crate::database::native::Row) -> crate::Result<Self> {
		let kind: String = row.try_get("target_kind")?;
		let target_kind = serde_json::from_value(serde_json::Value::String(kind))?;
		Ok(Self {
			scratch_space_id: row.try_get("scratch_space_id")?,
			scratch_space: ForeignKeyField::new(),
			id: row.try_get("id")?,
			tenant: row.try_get("tenant")?,
			thread_id: row.try_get("thread_id")?,
			thread: ForeignKeyField::new(),
			target: row.try_get("target")?,
			target_kind,
			created_at: row.try_get("created_at")?,
			created_by: row.try_get("created_by")?,
		})
	}
}
impl From<Conversation> for aidash_domain::Conversation {
	fn from(record: Conversation) -> Self {
		Self {
			scratch_space_id: record.scratch_space_id,
			id: record.id,
			thread_id: record.thread_id,
			target: record.target,
			target_kind: match record.target_kind {
				ConversationTargetKind::Agent => "agent",
				ConversationTargetKind::Node => "node",
			}
			.into(),
			created_at: record.created_at,
			created_by: record.created_by,
		}
	}
}
