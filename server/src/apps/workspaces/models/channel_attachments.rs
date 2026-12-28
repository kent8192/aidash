//! Persistent channel_attachments records.

use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "channel_attachments")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelAttachment {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,

	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "channel_attachments_thread_id_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(field_type = "text")]
	pub uploaded_by: String,
	#[field]
	pub idempotency_key: uuid::Uuid,
	#[field(field_type = "text")]
	pub filename: String,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub size_bytes: i64,
	#[field(default = 0)]
	pub position: i32,
	#[field(null = true)]
	pub content: Option<Vec<u8>>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "channel_attachments_object_fkey",
		db_index = false,
		null = true,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub object: ForeignKeyField<crate::apps::execution::capabilities::models::CoreObjects>,
	#[field(null = true)]
	pub width: Option<i32>,
	#[field(null = true)]
	pub height: Option<i32>,
	#[field(null = true)]
	pub duration_ms: Option<i64>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "channel_attachments_wav_object_fkey",
		db_index = false,
		null = true,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub wav_object: ForeignKeyField<crate::apps::execution::capabilities::models::CoreObjects>,
	#[field(field_type = "text", null = true)]
	pub wav_sha256: Option<String>,
	#[field(null = true)]
	pub wav_size_bytes: Option<i64>,
	/// Denormalized business reference; the typed relation is authoritative.
	#[field(db_column = "message_id", null = true)]
	pub message_key: Option<uuid::Uuid>,
	#[field(null = true)]
	pub planned_completion: Option<uuid::Uuid>,
	/// The Image Description its uploader wrote for an image (#622).
	#[field(field_type = "text", null = true)]
	pub description: Option<String>,
	/// The Deliverable this is a copy of, when a Task attached it (ADR 0253).
	#[field(null = true)]
	pub deliverable_id: Option<uuid::Uuid>,
}

use crate::apps::workspaces::repositories::lineage::outputs::hand_over_attachments_in;
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
pub(crate) struct CompletionAttachment<'a> {
	pub id: Uuid,
	pub thread: Uuid,
	pub sender: &'a str,
	pub message: Uuid,
	pub filename: &'a str,
	pub media_type: &'a str,
	pub digest: &'a str,
	pub size: u64,
	pub object: Uuid,
}

impl ChannelAttachment {
	/// Reads one attachment of `thread` for another app, which must not query
	/// this table itself.
	pub(crate) async fn state_in(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		id: Uuid,
	) -> Result<Option<aidash_domain::threads::channels::AttachmentState>> {
		Ok(Self::objects()
			.filter(Self::field_id().eq(id))
			.filter(Self::field_thread_id().eq(thread))
			.limit(1)
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.next()
			.map(Into::into))
	}
	/// Name the Deliverable that `id` is a copy of. Copies of the row keep it.
	pub(crate) async fn set_deliverable_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		deliverable: aidash_domain::settlement::DeliverableId,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("channel_attachments"))
			.value(Alias::new("deliverable_id"), deliverable.as_uuid())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
	pub(crate) async fn has_media_in(
		tx: &mut dyn TransactionExecutor,
		message: Uuid,
	) -> Result<bool> {
		Ok(!Self::objects()
			.filter(Self::field_message_key().eq(Some(message)))
			.limit(1)
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.is_empty())
	}
	/// Attach the existing content objects (or legacy bytes) to a new
	/// same-Tenant message. Both the message and its references commit together.
	pub(crate) async fn copy_message(
		tx: &mut dyn TransactionExecutor,
		source: &aidash_domain::Message,
		destination: &aidash_domain::Message,
	) -> Result<()> {
		let attachments = Self::objects()
			.filter(Self::field_thread_id().eq(source.thread_id))
			.filter(Self::field_message_key().eq(Some(source.id)))
			.all_with_executor(&mut *tx)
			.await
			.map_err(FrameworkError::from)?;
		let Some(tenant) = attachments.first().map(|file| file.tenant.clone()) else {
			return Ok(());
		};
		let mut copies = Vec::with_capacity(attachments.len());
		for mut attachment in attachments {
			attachment.id = Uuid::new_v4();
			copies.push(attachment.id);
			attachment.idempotency_key = attachment.id;
			attachment.thread_id = destination.thread_id;
			attachment.thread = ForeignKeyField::new();
			attachment.message_key = Some(destination.id);
			attachment.planned_completion = None;
			Self::objects()
				.insert_with_executor(&mut *tx, &attachment)
				.await
				.map_err(FrameworkError::from)?;
		}
		hand_over_attachments_in(tx, &tenant, destination.thread_id, destination.id, &copies).await
	}

	/// Bind the previously verified local snapshots to the sender's private Thread.
	pub(crate) async fn attach_exchange(
		tx: &mut dyn TransactionExecutor,
		sender: &aidash_domain::Message,
		exchange: Uuid,
		ids: &[Uuid],
		capacity: &aidash_domain::capacity::DeploymentCapacity,
	) -> Result<Vec<Self>> {
		let sorted = crate::database::lock_order::SortedIds::new(ids.iter().copied());
		let query = Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("thread_id").eq(Expr::value(sender.thread_id)))
			.and_where(Expr::col("uploaded_by").eq(Expr::value(&sender.sender)))
			.and_where(Expr::col("planned_completion").eq(Expr::value(exchange)))
			.and_where(Expr::col("id").is_in(sorted.iter().copied().map(Expr::value)))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned();
		let mut files = crate::database::lock_order::late::query_all_models::<Self>(
			&mut *tx,
			crate::database::lock_order::LockResource::ChannelAttachments,
			sorted
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			query,
			Some("id"),
		)
		.await?;
		if files.len() != ids.len()
			|| files
				.iter()
				.any(|file| file.message_key.is_some() || file.object_id.is_none())
		{
			return Err(Error::Conflict(
				"The staged file exchange is unavailable.".into(),
			));
		}
		let limits = crate::apps::execution::repositories::capacity_limits::effective(
			&mut *tx,
			&files[0].tenant,
			capacity,
		)
		.await?;
		let bytes = files.iter().fold(0u64, |total, file| {
			total.saturating_add(file.size_bytes as u64)
		});
		limits.check_completion_attachments(files.len(), bytes)?;
		files.sort_by_key(|file| ids.iter().position(|id| id == &file.id));
		for (position, file) in files.iter_mut().enumerate() {
			let (sql, values) = Query::update()
				.table(Alias::new("channel_attachments"))
				.value_expr(Alias::new("message_id"), Expr::value(sender.id))
				.value_expr(Alias::new("position"), Expr::value(position as i32))
				.and_where(Expr::col("id").eq(Expr::value(file.id)))
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
			file.message_key = Some(sender.id);
			file.position = position as i32;
		}
		hand_over_attachments_in(tx, &files[0].tenant, sender.thread_id, sender.id, ids).await?;
		Ok(files)
	}

	/// Read exactly the ordered files bound by the sender's approved exchange.
	/// A missing or replaced source cannot become a partial recipient message.
	pub(crate) async fn exchange_source(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		sender: &str,
		held: &aidash_domain::agent_result::DeferredExchange,
	) -> Result<Vec<Self>> {
		let mut files = Self::objects()
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.filter(Self::field_message_key().eq(Some(held.source)))
			.filter(Self::field_planned_completion().eq(Some(held.exchange)))
			.filter(Self::field_uploaded_by().eq(sender.to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?;
		files.sort_by_key(|file| file.position);
		if files.is_empty()
			|| files
				.iter()
				.map(|file| file.id)
				.ne(held.attachments.iter().copied())
		{
			return Err(Error::Conflict(
				"The original team file exchange is no longer available.".into(),
			));
		}
		Ok(files)
	}

	pub(crate) fn exchanged_id(source: Uuid, destination_key: &str) -> Uuid {
		Uuid::new_v5(&source, destination_key.as_bytes())
	}

	pub(crate) async fn copy_exchange(
		tx: &mut dyn TransactionExecutor,
		files: &[Self],
		destination: &aidash_domain::Message,
		key: &str,
	) -> Result<()> {
		let Some(tenant) = files.first().map(|file| file.tenant.as_str()) else {
			return Ok(());
		};
		let mut copies = Vec::with_capacity(files.len());
		for file in files {
			let mut file = file.clone();
			file.id = Self::exchanged_id(file.id, key);
			copies.push(file.id);
			file.idempotency_key = file.id;
			file.thread_id = destination.thread_id;
			file.thread = ForeignKeyField::new();
			file.message_key = Some(destination.id);
			file.planned_completion = None;
			Self::objects()
				.insert_with_executor(&mut *tx, &file)
				.await
				.map_err(FrameworkError::from)?;
		}
		hand_over_attachments_in(tx, tenant, destination.thread_id, destination.id, &copies).await
	}

	pub(crate) async fn stage_completion(
		tx: &mut dyn TransactionExecutor,
		input: CompletionAttachment<'_>,
	) -> Result<()> {
		let (sql, values) = Query::insert()
			.into_table(Alias::new("channel_attachments"))
			.columns(
				[
					"id",
					"thread_id",
					"uploaded_by",
					"idempotency_key",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"object_id",
					"tenant",
					"planned_completion",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				Expr::value(input.id).into(),
				Expr::value(input.thread).into(),
				Expr::value(input.sender).into(),
				Expr::value(input.id).into(),
				Expr::value(input.filename).into(),
				Expr::value(input.media_type).into(),
				Expr::value(input.digest).into(),
				Expr::value(input.size as i64).into(),
				Expr::value(input.object).into(),
				crate::database::scope::tenant_of("threads", "id", input.thread),
				Expr::value(input.message).into(),
			])
			.expect("one value per column")
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	pub(crate) async fn attach_completion(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		message: Uuid,
		sender: &str,
		ids: &[Uuid],
		file: &aidash_domain::capacity::DeploymentCapacity,
	) -> Result<()> {
		if ids.is_empty() {
			return Ok(());
		}
		if ids.iter().collect::<std::collections::BTreeSet<_>>().len() != ids.len() {
			return Err(Error::Invalid(
				"Invalid Completion Message attachment count".into(),
			));
		}
		let sorted = crate::database::lock_order::SortedIds::new(ids.iter().copied());
		let query = Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("uploaded_by").eq(Expr::value(sender)))
			.and_where(Expr::col("planned_completion").eq(Expr::value(message)))
			.and_where(Expr::col("id").is_in(sorted.iter().copied().map(Expr::value)))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned();
		let rows = crate::database::lock_order::late::query_all_models::<Self>(
			&mut *tx,
			crate::database::lock_order::LockResource::ChannelAttachments,
			sorted
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			query,
			Some("id"),
		)
		.await?;
		if rows.len() != ids.len()
			|| rows
				.iter()
				.any(|record| record.message_key.is_some_and(|id| id != message))
		{
			return Err(Error::Invalid(
				"Completion Message attachments are unavailable".into(),
			));
		}
		let bytes = rows
			.iter()
			.fold(0u64, |sum, row| sum.saturating_add(row.size_bytes as u64));
		let limits = crate::apps::execution::repositories::capacity_limits::effective(
			&mut *tx,
			&rows[0].tenant,
			file,
		)
		.await?;
		limits.check_completion_attachments(ids.len(), bytes)?;
		for (position, id) in ids.iter().enumerate() {
			let (sql, values) = Query::update()
				.table(Alias::new("channel_attachments"))
				.value_expr(Alias::new("message_id"), Expr::value(message))
				.value_expr(Alias::new("position"), Expr::value(position as i32))
				.and_where(Expr::col("id").eq(Expr::value(*id)))
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
		}
		Ok(())
	}

	pub(crate) async fn attach_run_media_in(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		message: Uuid,
		principal: &str,
		ids: &[Uuid],
	) -> Result<Vec<Self>> {
		// No count or size cap (#1168 decision 12).
		if ids.is_empty() {
			return Err(Error::Invalid("run media input names no attachment".into()));
		}
		if ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len() {
			return Err(Error::Invalid("attachment ids must be unique".into()));
		}
		let sorted = crate::database::lock_order::SortedIds::new(ids.iter().copied());
		let query = Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("uploaded_by").eq(Expr::value(principal)))
			.and_where(Expr::col("id").is_in(sorted.iter().copied().map(Expr::value)))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned();
		let mut records = crate::database::lock_order::late::query_all_models::<Self>(
			tx,
			crate::database::lock_order::LockResource::ChannelAttachments,
			sorted
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			query,
			Some("id"),
		)
		.await?;
		if records.len() != ids.len() {
			return Err(Error::NotFound("attachment unavailable".into()));
		}
		if records
			.iter()
			.any(|record| record.message_key.is_some_and(|id| id != message))
		{
			return Err(Error::Conflict(
				"attachment is already linked to another message".into(),
			));
		}
		let saved = Self::objects()
			.filter(Self::field_thread_id().eq(thread))
			.filter(Self::field_message_key().eq(Some(message)))
			.order_by(&["position", "id"])
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?;
		if !saved.is_empty() && saved.iter().map(|row| row.id).collect::<Vec<_>>() != ids {
			return Err(Error::Conflict(
				"run message attachment order changed".into(),
			));
		}
		for (position, id) in ids.iter().enumerate() {
			let (sql, values) = Query::update()
				.table(Alias::new("channel_attachments"))
				.value("message_id", message)
				.value(
					"position",
					i32::try_from(position)
						.map_err(|_| Error::Invalid("too many attachments".into()))?,
				)
				.and_where(Expr::col("id").eq(Expr::value(*id)))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("message_id").is_null())
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
		}
		let mut ordered = Vec::with_capacity(ids.len());
		for id in ids {
			let index = records
				.iter()
				.position(|row| row.id == *id)
				.expect("validated attachment id");
			ordered.push(records.remove(index));
		}
		Ok(ordered)
	}
}

impl crate::database::Record for ChannelAttachment {
	fn decode(row: &crate::database::native::Row) -> crate::Result<Self> {
		Ok(Self {
			id: row.try_get("id")?,
			tenant: row.try_get("tenant")?,
			thread_id: row.try_get("thread_id")?,
			thread: ForeignKeyField::new(),
			uploaded_by: row.try_get("uploaded_by")?,
			idempotency_key: row.try_get("idempotency_key")?,
			filename: row.try_get("filename")?,
			media_type: row.try_get("media_type")?,
			sha256: row.try_get("sha256")?,
			size_bytes: row.try_get("size_bytes")?,
			position: row.try_get("position")?,
			content: row.try_get("content")?,
			object_id: row.try_get("object_id")?,
			object: ForeignKeyField::new(),
			width: row.try_get("width")?,
			height: row.try_get("height")?,
			duration_ms: row.try_get("duration_ms")?,
			wav_object_id: row.try_get("wav_object_id")?,
			wav_object: ForeignKeyField::new(),
			wav_sha256: row.try_get("wav_sha256")?,
			wav_size_bytes: row.try_get("wav_size_bytes")?,
			message_key: row.try_get("message_id")?,
			planned_completion: row.try_get("planned_completion")?,
			description: row.try_get("description")?,
			deliverable_id: row.try_get("deliverable_id")?,
		})
	}
}
impl From<ChannelAttachment> for aidash_domain::threads::channels::AttachmentState {
	fn from(row: ChannelAttachment) -> Self {
		Self {
			id: row.id,
			thread_id: row.thread_id,
			uploaded_by: row.uploaded_by,
			idempotency_key: row.idempotency_key,
			filename: row.filename,
			media_type: row.media_type,
			sha256: row.sha256,
			size_bytes: row.size_bytes,
			content: row.content,
			object_id: row.object_id,
			message_id: row.message_key,
			description: row.description,
		}
	}
}
