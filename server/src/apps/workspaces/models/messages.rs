//! Persistent messages records.
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::associations::ForeignKeyField;

use crate::apps::execution::models::event_records;
use crate::apps::workspaces::serializers::entities::Message as MessageContract;
use crate::{Error, Result};
use aidash_domain::agent_result::CompletionNotice;
use aidash_domain::deliverable::{Completion, CompletionDetails};
use aidash_domain::provenance::{Audience, Content, ContentKind, Publication};
use aidash_domain::scratch::fold::FoldResult;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::{Row, TransactionExecutor};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "messages")]
#[derive(Serialize, Deserialize)]
pub struct Message {
	#[field(null = true)]
	pub causing_event: Option<i64>,
	#[field(null = true, field_type = "text")]
	pub dedup_key: Option<String>,
	#[field(null = true)]
	pub trace_id: Option<Uuid>,

	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "messages_thread_id_fkey",
		db_index = false
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(field_type = "text")]
	pub sender: String,
	#[field(field_type = "text")]
	pub content: String,
	#[field(field_type = "text", null = true)]
	pub idempotency_key: Option<String>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	/// The Run that published this message on this Node; see the contract.
	#[field(null = true)]
	pub run_id: Option<uuid::Uuid>,
	#[field(null = true)]
	pub completion: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(field_type = "text", null = true)]
	pub reopen_status: Option<String>,
}

/// Only a new Message can supply this pair. Its immediate composite foreign key
/// keeps the Thread in this Tenant for the rest of the publishing transaction.
pub(crate) struct MessageThread {
	tenant: String,
	id: Uuid,
}

impl MessageThread {
	fn from_insert(row: Row) -> Result<(MessageContract, Self)> {
		let tenant = row.get::<String>("tenant").map_err(FrameworkError::from)?;
		let message: MessageContract =
			serde_json::from_value(QueryRow::from_backend_row(row).data)?;
		let id = message.thread_id;
		Ok((message, Self { tenant, id }))
	}

	pub(crate) fn owner(&self) -> (&str, Uuid) {
		(&self.tenant, self.id)
	}
}

/// One decision controls both local authorship and the producer in the Run ledger.
#[derive(Clone)]
pub(crate) enum Publisher {
	Run(Uuid),
	Person,
	System,
	/// A system notice carries another Run's provenance without becoming
	/// a result authored by that Run (e.g. a Work Queue delivery).
	SystemRelay(Uuid),
	Combined(Vec<Uuid>),
}

impl Publisher {
	pub(crate) fn notice(
		texts: &[aidash_domain::agent_result::NoticeText],
		sender: Option<Uuid>,
	) -> Self {
		let mut runs: Vec<_> = texts
			.iter()
			.flat_map(|text| text.producers())
			.chain(sender)
			.collect();
		runs.sort_unstable();
		runs.dedup();
		match runs.as_slice() {
			[] => Self::System,
			[run] => Self::SystemRelay(*run),
			_ => Self::Combined(runs),
		}
	}

	fn author(&self) -> Option<Uuid> {
		match self {
			Self::Run(id) => Some(*id),
			Self::Person | Self::System | Self::SystemRelay(_) | Self::Combined(_) => None,
		}
	}

	fn producer(&self) -> Option<Uuid> {
		match self {
			Self::Run(id) | Self::SystemRelay(id) => Some(*id),
			Self::Person | Self::System | Self::Combined(_) => None,
		}
	}
}

/// Parameters for publishing a Thread message alongside its Run Input edge.
pub(crate) struct NewMessage<'a> {
	pub thread: Uuid,
	pub sender: &'a str,
	pub content: &'a str,
	pub key: Option<&'a str>,
	pub publisher: Publisher,
	pub cause: Option<(i64, &'a str, Uuid)>,
}

/// The durable receipt also retains internal failure data used to settle the Run.
#[derive(Serialize, Deserialize)]
struct StoredCompletion {
	#[serde(flatten)]
	details: CompletionDetails,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	harness_failure: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	fold: Option<FoldResult>,
	/// Whether the parent Task was told of a `fold` that withheld files.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	fold_reported: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	external_agent_signal: Option<aidash_domain::external_agent::ExternalAgentSignal>,
}

impl Message {
	pub(crate) fn into_completion(self, task_id: Uuid) -> Result<Completion> {
		let stored = self
			.completion
			.ok_or_else(|| Error::Conflict("Message is not a Completion Message".into()))?;
		let StoredCompletion {
			details,
			harness_failure,
			fold,
			fold_reported: _,
			external_agent_signal,
		} = serde_json::from_value(stored.0)?;
		if details.task_id != task_id {
			return Err(Error::Conflict("Completion belongs to another Task".into()));
		}
		Ok(Completion {
			message_id: self.id,
			text: self.content,
			report: details.report,
			verdict: details.verdict,
			outcome: details.outcome,
			outcome_reason: details.outcome_reason,
			harness_failure,
			fold,
			external_agent_signal,
			attachments: details.attachments,
			deliverable: details.deliverable,
		})
	}

	#[cfg(test)]
	pub(crate) async fn insert_completion_fixture(
		tx: &mut dyn TransactionExecutor,
		task: &aidash_domain::Task,
		sender: &str,
		key: &str,
		run: Option<Uuid>,
		completion: &aidash_domain::deliverable::Completion,
		file: &aidash_domain::capacity::DeploymentCapacity,
	) -> Result<MessageContract> {
		Ok(
			Self::insert_completion(tx, task, sender, key, run, completion, file)
				.await?
				.0,
		)
	}

	async fn insert_completion(
		tx: &mut dyn TransactionExecutor,
		task: &aidash_domain::Task,
		sender: &str,
		key: &str,
		run: Option<Uuid>,
		completion: &aidash_domain::deliverable::Completion,
		file: &aidash_domain::capacity::DeploymentCapacity,
	) -> Result<(MessageContract, MessageThread)> {
		let details = CompletionDetails {
			task_id: task.id,
			report: completion.report.clone(),
			verdict: completion.verdict.clone(),
			outcome: completion.outcome,
			outcome_reason: completion.outcome_reason.clone(),
			attachments: completion.attachments.clone(),
			deliverable: completion.deliverable.clone(),
		};
		let stored = StoredCompletion {
			details,
			harness_failure: completion.harness_failure.clone(),
			fold: completion.fold.clone(),
			fold_reported: false,
			external_agent_signal: completion.external_agent_signal.clone(),
		};
		let (sql, values) = Query::insert()
			.into_table(Alias::new("messages"))
			.columns(
				[
					"id",
					"thread_id",
					"sender",
					"content",
					"idempotency_key",
					"run_id",
					"tenant",
					"completion",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				Expr::value(completion.message_id).into(),
				Expr::value(task.thread_id).into(),
				Expr::value(sender).into(),
				Expr::value(&completion.text).into(),
				Expr::value(key).into(),
				Expr::value(run).into(),
				crate::database::scope::tenant_of("threads", "id", task.thread_id),
				Expr::value(serde_json::to_value(stored)?).into(),
			])
			.expect("one value per column")
			.returning_all()
			.build(PostgresQueryBuilder);
		let row = tx.fetch_one(&sql, convert_values(values)).await?;
		let (message, owner) = MessageThread::from_insert(row)?;
		super::ChannelAttachment::attach_completion(
			tx,
			task.thread_id,
			message.id,
			sender,
			&completion.attachments,
			file,
		)
		.await?;
		event_records::append(
			tx,
			Some(task.thread_id),
			"message.created",
			json!({"id": message.id, "thread_id": task.thread_id}),
		)
		.await?;
		Ok((message, owner))
	}

	/// Keep the host delta on the same receipt as the Fold result. Its Layer
	/// can be collected immediately after publication.
	pub(crate) async fn record_card_delta(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		delta: &aidash_domain::threads::kanban::CardFileDeltaSummary,
		prior: Uuid,
	) -> Result<()> {
		// orm-query-exception: merge host metadata into the receipt atomically.
		let (sql, values) = Query::update()
			.table("messages")
			.value_expr(
				"completion",
				Expr::cust_with_values(
					"completion || CAST(? AS jsonb)",
					[
						json!({"card_file_deltas":delta,"prior_space_base_version_id":prior})
							.to_string(),
					],
				),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("completion").is_not_null())
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Internal(format!("Missing Fold receipt {id}")));
		}
		Ok(())
	}

	/// Record what a deferred Fold came to on the Completion Message `id` that
	/// is already there, and add what Aidash says about it to the report (#1735).
	pub(crate) async fn record_fold(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		report: &[CompletionNotice],
		result: &FoldResult,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("messages"))
			.value_expr(
				Alias::new("completion"),
				Expr::cust_with_values(
					"jsonb_set(completion || CAST(? AS jsonb), '{report}', \
					 COALESCE(completion -> 'report', '[]'::jsonb) || CAST(? AS jsonb))",
					[
						json!({"fold": result, "fold_reported": false}).to_string(),
						serde_json::to_string(report)?,
					],
				),
			)
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.and_where(Expr::col(Alias::new("completion")).is_not_null())
			.build(PostgresQueryBuilder);
		let updated = tx.execute(&sql, convert_values(values)).await?;
		if updated.rows_affected != 1 {
			return Err(Error::Internal(format!(
				"Completion Message {id} is missing for its Fold's result"
			)));
		}
		Ok(())
	}

	/// The Tasks among the Completion Messages `ids` whose Fold withheld files,
	/// with the reason. Each is answered once, to the Task that takes it.
	pub(crate) async fn take_withheld_folds(
		tx: &mut dyn TransactionExecutor,
		ids: &[Uuid],
	) -> Result<Vec<(Uuid, String)>> {
		let update = Query::update()
			.table(Alias::new("messages"))
			.value_expr(
				Alias::new("completion"),
				Expr::cust("completion || '{\"fold_reported\": true}'::jsonb"),
			)
			.and_where(Expr::col("id").is_in(ids.iter().map(|id| Expr::value(*id))))
			.and_where(Expr::cust(
				"completion #>> '{fold,result}' IN ('conflict', 'refused', 'participant_failed')",
			))
			.and_where(Expr::cust(
				"COALESCE(completion ->> 'fold_reported', 'false') = 'false'",
			))
			.returning([Alias::new("id"), Alias::new("completion")])
			.to_string(PostgresQueryBuilder);
		let rows = crate::database::native::query_as::<(Uuid, serde_json::Value)>(&update)
			.columns(&["id", "completion"])
			.fetch_all(tx)
			.await?;
		let mut withheld = Vec::with_capacity(rows.len());
		for (_, completion) in rows {
			let stored: StoredCompletion = serde_json::from_value(completion)?;
			if let Some(reason) = stored.fold.as_ref().and_then(FoldResult::withheld) {
				withheld.push((stored.details.task_id, reason.to_owned()));
			}
		}
		withheld.sort();
		Ok(withheld)
	}

	#[cfg(test)]
	pub(crate) async fn insert_fixture(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		run: Option<Uuid>,
	) -> Result<MessageContract> {
		Ok(Self::insert(
			tx,
			Self::keyed_id(thread, key),
			&NewMessage {
				thread,
				sender,
				content,
				key: Some(key),
				publisher: run.map_or(Publisher::Person, Publisher::Run),
				cause: None,
			},
		)
		.await?
		.0)
	}

	pub(crate) fn keyed_id(thread: Uuid, key: &str) -> Uuid {
		Uuid::new_v5(&thread, key.as_bytes())
	}

	/// Attach the routing decision to a Message just posted through the Thread API.
	pub(crate) async fn record_routing(
		tx: &mut dyn TransactionExecutor,
		message: &mut MessageContract,
		event: &aidash_domain::topology::journal::Event,
	) -> Result<()> {
		let sequence = i64::try_from(event.sequence)
			.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?;
		let (sql, values) = Query::update()
			.table(Alias::new("messages"))
			.value(Alias::new("causing_event"), sequence)
			.value(Alias::new("dedup_key"), event.dedup_key.clone())
			.value(Alias::new("trace_id"), event.trace_id)
			.and_where(Expr::col("id").eq(Expr::value(message.id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		message.causing_event = Some(sequence);
		message.dedup_key = Some(event.dedup_key.clone());
		message.trace_id = Some(event.trace_id);
		Ok(())
	}

	async fn insert(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		new: &NewMessage<'_>,
	) -> Result<(MessageContract, Option<MessageThread>)> {
		let NewMessage {
			thread,
			sender,
			content,
			key,
			ref publisher,
			cause,
		} = *new;
		let run = publisher.author();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("messages"))
			.columns([
				Alias::new("id"),
				Alias::new("thread_id"),
				Alias::new("sender"),
				Alias::new("content"),
				Alias::new("idempotency_key"),
				Alias::new("run_id"),
				Alias::new("tenant"),
				Alias::new("causing_event"),
				Alias::new("dedup_key"),
				Alias::new("trace_id"),
			])
			.values_expr(vec![
				Expr::value(id).into(),
				Expr::value(thread).into(),
				Expr::value(sender).into(),
				Expr::value(content).into(),
				Expr::value(key).into(),
				Expr::value(run).into(),
				crate::database::scope::tenant_of("threads", "id", thread),
				Expr::value(cause.map(|c| c.0)).into(),
				Expr::value(cause.map(|c| c.1.to_owned())).into(),
				Expr::value(cause.map(|c| c.2)).into(),
			])
			.expect("one value per column")
			.on_conflict(
				OnConflict::columns([Alias::new("idempotency_key")])
					.do_nothing()
					.to_owned(),
			)
			.returning_all()
			.build(PostgresQueryBuilder);
		if let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? {
			let (message, owner) = MessageThread::from_insert(row)?;
			event_records::append(tx, Some(thread), "message.created", json!(message)).await?;
			if let Some(run) = run {
				crate::apps::workspaces::repositories::lineage::outputs::hand_over_named_in(
					tx,
					&owner.tenant,
					&message,
					run,
				)
				.await?;
			}
			Ok((message, Some(owner)))
		} else {
			let key = key.ok_or_else(|| Error::Conflict("unkeyed message conflict".into()))?;
			let message = Self::objects()
				.filter(Self::field_idempotency_key().eq(Some(key.to_owned())))
				.all_with_executor(tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or_else(|| Error::NotFound("message".into()))?;
			// The publishing Run is part of the input: a replay that would bind
			// another Run's citations, or none, is a reused key.
			if message.thread_id() != thread
				|| message.sender != sender
				|| message.content != content
				|| message.run_id != run
			{
				return Err(Error::Conflict("message idempotency key reused".into()));
			}
			Ok((message.into(), None))
		}
	}

	pub(crate) async fn publish_message(
		tx: &mut dyn TransactionExecutor,
		new: NewMessage<'_>,
		audience: Audience,
	) -> Result<MessageContract> {
		Ok(Self::publish_message_keyed(tx, new, audience).await?.0)
	}

	/// A replay returns its original receipt without delivering to a new audience.
	pub(crate) async fn publish_message_keyed(
		tx: &mut dyn TransactionExecutor,
		new: NewMessage<'_>,
		audience: Audience,
	) -> Result<(MessageContract, bool)> {
		let id = new
			.key
			.map_or_else(Uuid::new_v4, |key| Self::keyed_id(new.thread, key));
		Self::publish(tx, id, new, Some(audience), &[]).await
	}

	/// A stored message with the producer and the audience it was published with.
	pub(crate) async fn published(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<Option<(MessageContract, Publication, Vec<Uuid>)>> {
		let Some(message) = Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
		else {
			return Ok(None);
		};
		let publication = crate::apps::identity::services::run_inputs::published(
			tx,
			Content::new(ContentKind::Message, id),
		)
		.await?;
		Ok(publication.map(|(publication, runs)| (message.into(), publication, runs)))
	}

	/// Composer posts retain their random IDs, including posts with a replay key.
	pub(crate) async fn publish_person(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: Option<&str>,
		audience: Audience,
	) -> Result<(MessageContract, bool)> {
		let new = NewMessage {
			thread,
			sender,
			content,
			key,
			publisher: Publisher::Person,
			cause: None,
		};
		Self::publish(tx, Uuid::new_v4(), new, Some(audience), &[]).await
	}

	/// The author is on another Node. The caller records grant ownership
	/// even when only a person receives this post at Home.
	pub(crate) async fn publish_remote(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		recipient: Option<Uuid>,
		attachments: &[Uuid],
	) -> Result<(MessageContract, bool)> {
		let new = NewMessage {
			thread,
			sender,
			content,
			key: Some(key),
			publisher: Publisher::System,
			cause: None,
		};
		Self::publish(
			tx,
			Uuid::new_v4(),
			new,
			recipient.map(Audience::Run),
			attachments,
		)
		.await
	}

	async fn publish(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		new: NewMessage<'_>,
		audience: Option<Audience>,
		remote_attachments: &[Uuid],
	) -> Result<(MessageContract, bool)> {
		let (message, inserted_thread) = Self::insert(tx, id, &new).await?;
		if let (Some(thread), Some(audience)) = (&inserted_thread, audience) {
			Self::publish_inputs(tx, thread, message.id, new.publisher, audience).await?;
			for &id in remote_attachments {
				crate::apps::identity::services::run_inputs::publish_message_input(
					tx,
					thread,
					&Publication {
						content: Content::new(ContentKind::Attachment, id),
						producer: None,
						audience,
						subnode_handoff: false,
					},
					&[],
				)
				.await?;
			}
		}
		Ok((message, inserted_thread.is_some()))
	}

	async fn publish_inputs(
		tx: &mut dyn TransactionExecutor,
		thread: &MessageThread,
		message_id: Uuid,
		publisher: Publisher,
		audience: Audience,
	) -> Result<()> {
		crate::apps::identity::services::run_inputs::publish_message_input(
			tx,
			thread,
			&Publication {
				content: Content::new(ContentKind::Message, message_id),
				producer: publisher.producer(),
				audience,
				subnode_handoff: false,
			},
			match &publisher {
				Publisher::Combined(runs) => runs,
				_ => &[],
			},
		)
		.await?;
		Ok(())
	}

	/// Append a Completion Message and publish its Run Input edges.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn publish_completion(
		tx: &mut dyn TransactionExecutor,
		task: &aidash_domain::Task,
		sender: &str,
		key: &str,
		publisher: Publisher,
		completion: &aidash_domain::deliverable::Completion,
		file: &aidash_domain::capacity::DeploymentCapacity,
		audience: Audience,
	) -> Result<MessageContract> {
		let (message, thread) =
			Self::insert_completion(tx, task, sender, key, publisher.author(), completion, file)
				.await?;
		Self::publish_inputs(tx, &thread, message.id, publisher, audience).await?;
		Ok(message)
	}
}

impl crate::database::Record for Message {
	fn decode(row: &crate::database::native::Row) -> crate::Result<Self> {
		Ok(Self {
			id: row.try_get("id")?,
			causing_event: row.try_get("causing_event")?,
			dedup_key: row.try_get("dedup_key")?,
			trace_id: row.try_get("trace_id")?,

			reopen_status: row.try_get("reopen_status")?,
			tenant: row.try_get("tenant")?,
			thread_id: row.try_get("thread_id")?,
			thread: ForeignKeyField::new(),
			sender: row.try_get("sender")?,
			content: row.try_get("content")?,
			completion: row
				.try_get::<Option<serde_json::Value>>("completion")?
				.map(Into::into),
			idempotency_key: row.try_get("idempotency_key")?,
			created_at: row.try_get("created_at")?,
			run_id: row.try_get("run_id")?,
		})
	}
}
