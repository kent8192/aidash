//! Atomic input admission, history import, and message binding.
use super::{Run, RunInput};
use crate::apps::execution::serializers::run_inputs::RunInput as InputContract;
use crate::apps::execution::services::input_ledger::{
	closing, context_size, input_size, reference_size, require_admission, summarized_input_frontier,
};
use crate::apps::workspaces::models::{Publisher, Task, states::TaskStatus};
use crate::apps::workspaces::serializers::entities::{
	Message as MessageContract, Run as RunContract,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::domain::nonempty;
use crate::{Error, Result};
use aidash_domain::run_input::{
	CONFIRMED_PLAN_INPUT_PREFIX, EXTERNAL_ASK_AGAIN_KEY, TEAM_FILE_EXCHANGE_SUFFIX,
	TEAM_NOTICE_PREFIX,
};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoIden, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use uuid::Uuid;

use aidash_domain::agent_result::{NoticeText, PodNotice, render_texts};
use aidash_domain::run_input::BACKGROUND_EXIT_PREFIX;

enum Publication {
	Append { publisher: Publisher },
	Existing(Uuid),
	TopologyRequest(Uuid),
	Team(Uuid),
}

impl RunInput {
	/// The sequence of the input `key` in the inbox of `run`.
	pub(crate) async fn sequence(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
	) -> Result<Option<i64>> {
		crate::database::native::query_scalar::<i64>(
			&Query::select()
				.column(Alias::new("seq"))
				.from(Alias::new("run_inputs"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await
	}

	pub(crate) async fn request_wake(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		reason: &str,
	) -> Result<()> {
		// The lock orders this producer as the Thread wait triggers order
		// theirs (`aidash_thread_task_activation`). Callers may already hold
		// locks above rank 1540 (for example CardHeads/SubnodeJournal in
		// reconcile_subnode), so acquire non-blockingly like finalization::wakes.
		let acquired = lock_order::try_advisory_xact(
			tx,
			LockResource::AdvisoryThreadWait,
			LockKey::Uuid(run),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![
					Expr::value(format!("aidash:thread-wait:{run}")).into(),
					Expr::value(71_500_644_i64).into(),
				],
			)],
		)
		.await?;
		if !acquired {
			return Err(if crate::database::sweep::active() {
				crate::Error::SweepBusy("Task wake")
			} else {
				crate::Error::TransactionPending
			});
		}
		crate::database::native::query(
			&Query::select()
				.expr(SimpleExpr::FunctionCall(
					"aidash_request_activation".into_iden(),
					vec![Expr::value(run).into(), Expr::value(reason).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		Ok(())
	}

	pub(crate) async fn for_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Vec<InputContract>> {
		Ok(Self::objects()
			.filter(Self::field_run_id().eq(run))
			.order_by(&["seq"])
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(|record| {
				let is_data =
					aidash_domain::run_input::RunInputKind::classify(&record.idempotency_key)
						.is_data();
				InputContract {
					seq: record.seq,
					sender: record.sender,
					content: record.content,
					idempotency_key: record.idempotency_key,
					message_id: record.message_id,
					reference_only: record.reference_only,
					is_data,
				}
			})
			.collect())
	}

	/// A message authored by the requester and already consumed by this Run.
	pub(crate) async fn observed_requester_message(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		run: Uuid,
		requester: &str,
		observed_through: i64,
		message: Uuid,
	) -> Result<bool> {
		let inputs = Self::objects()
			.filter(Self::field_tenant().eq(tenant.to_owned()))
			.filter(Self::field_run_id().eq(run))
			.filter(Self::field_message_id().eq(Some(message)))
			.filter(Self::field_sender().eq(requester.to_owned()))
			.filter(Self::field_seq().lte(observed_through))
			.limit(1)
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?;
		Ok(!inputs.is_empty())
	}

	async fn with_budget(
		tx: &mut dyn TransactionExecutor,
		run: &RunContract,
		limit: usize,
	) -> Result<(Vec<InputContract>, usize)> {
		let mut inputs = Self::for_run(tx, run.id).await?;
		let summarized_through = summarized_input_frontier(run);
		let mut used = 0_usize;
		for input in &mut inputs {
			// The harness pages strictly past the committed summary boundary;
			// exclude only entries covered by both summary and observed frontier.
			if input.seq <= summarized_through {
				continue;
			}
			if !input.reference_only
				&& used.saturating_add(input_size(&input.sender, &input.content)) > limit
				&& let Some(message) = input.message_id
			{
				let (sql, values) = Query::update()
					.table(Alias::new("run_inputs"))
					.value_expr(Alias::new("reference_only"), Expr::value(true))
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(Expr::col("idempotency_key").eq(Expr::value(&input.idempotency_key)))
					.and_where(Expr::col("message_id").eq(Expr::value(message)))
					.build(PostgresQueryBuilder);
				tx.execute(&sql, convert_values(values)).await?;
				input.reference_only = true;
			}
			if input.reference_only {
				if input
					.message_id
					.map_or(usize::MAX, |id| reference_size(&input.sender, id))
					> limit
				{
					return Err(Error::RecipientInputLimit(
						"run message reference exceeds the selected model's input limit".into(),
					));
				}
			} else {
				used = used.saturating_add(context_size(input));
			}
		}
		Ok((inputs, used))
	}

	/// Holds and reads a Run that comes next in the lock order. Production
	/// callers use [`Self::hold_run`] or [`Self::late_run`].
	#[cfg(test)]
	pub(crate) async fn locked_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<RunContract> {
		Self::locked_run_with(tx, run, crate::database::sweep::active()).await
	}

	/// Holds the Run without reading it, for a caller that writes the Run after
	/// rows that follow it (ADR 0256).
	pub(crate) async fn hold_run(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
		lock_order::scalar_optional::<Uuid>(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(run)],
			LockMode::NoKeyUpdate,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?
		.map(|_| ())
		.ok_or_else(|| Error::NotFound("run".into()))
	}

	/// Holds and reads a Run that may precede what the caller holds. Only such
	/// a Run is refused instead of waited for (ADR 0256).
	pub(crate) async fn late_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<RunContract> {
		let keys = [LockKey::Uuid(run)];
		let late = lock_order::late_in(&mut *tx, LockResource::TaskExecutions, &keys).await?;
		let nowait = late.is_some() || crate::database::sweep::active();
		Self::locked_run_with(tx, run, nowait).await
	}

	/// A Work Queue may already hold another Run or the global event lock.
	/// Preserve the database error so the transaction owner can retry the
	/// whole operation. A contended receiver is never absent (ADR 0215).
	pub(crate) async fn queue_receiver(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<RunContract> {
		Self::locked_run_with(tx, run, true).await
	}

	/// Protect the recipient FK parent before admission takes the leaf inbox lock.
	/// `lock` is the strongest lock this transaction asks for on the Run: a held
	/// one never gets stronger (ADR 0256).
	pub(crate) async fn reserve_recipient(
		tx: &mut dyn TransactionExecutor,
		recipient: Uuid,
		lock: LockMode,
	) -> Result<()> {
		// Admission writes the flag of a Run from before the input ledger.
		let ready = crate::database::native::query_scalar::<bool>(
			&Query::select()
				.column("ledger_worker_ready")
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(recipient)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let lock = match ready {
			Some(false) => lock.max(LockMode::NoKeyUpdate),
			_ => lock,
		};
		lock_order::scalar_one::<Uuid>(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(recipient)],
			lock,
			Some(NonBlocking::Nowait),
			Query::select()
				.column("id")
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(recipient)))
				.to_owned(),
		)
		.await?;
		Ok(())
	}

	/// Keeps the Run as it is until this transaction ends: nobody can end,
	/// stop or save it meanwhile. For a decision that relies on the Run being
	/// alive. Refuses (55P03) while another transaction writes the Run.
	pub(crate) async fn hold_reader(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<RunContract> {
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)));
		crate::database::contention::row(
			"task_executions",
			run,
			lock_order::query_optional(
				tx,
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(run)],
				LockMode::Share,
				Some(NonBlocking::Nowait),
				query,
				None,
			),
		)
		.await?
		.ok_or_else(|| Error::NotFound("run".into()))?;
		Self::read_run(tx, run).await
	}

	/// Locks the inbox head of `run` and reads the Run without locking its
	/// row, for a sender that only admits an input (#1847). Waits for another
	/// sender and for a transaction accepting a response or ending the Run,
	/// then reads its committed state. Nothing holding the head waits for a
	/// Run row, so waiting here cannot close a cycle.
	pub(crate) async fn inbox_receiver(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<RunContract> {
		if !super::RunInbox::lock_ordered(tx, run).await? {
			return Err(Error::NotFound("run".into()));
		}
		Self::read_run(tx, run).await
	}

	async fn locked_run_with(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		nowait: bool,
	) -> Result<RunContract> {
		let mut row = Query::select();
		row.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)));
		let behavior = nowait.then_some(NonBlocking::Nowait);
		crate::database::contention::row(
			"task_executions",
			run,
			lock_order::query_optional(
				tx,
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(run)],
				LockMode::NoKeyUpdate,
				behavior,
				row,
				None,
			),
		)
		.await?
		.ok_or_else(|| Error::NotFound("run".into()))?;
		Self::read_run(tx, run).await
	}

	/// Read on the caller's scoped transaction. This is a snapshot for
	/// evidence checks. A delivery writer still needs the exact receiver lock.
	pub(crate) async fn read_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<RunContract> {
		Run::objects()
			.filter(Run::field_id().eq(run))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.ok_or_else(|| Error::NotFound("run".into()))?
			.try_into()
	}

	async fn admit_with_media(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run_id: Uuid,
		(sender, content, key): (&str, &str, &str),
		limit: usize,
		media: bool,
		publication: Publication,
	) -> Result<bool> {
		if !media {
			nonempty(content, "message")?;
		}
		// An appended input also becomes a message of the Run's Thread, whose
		// audience key (2035) precedes the inbox head (3500). A Run never moves
		// to another Thread, so the unlocked read names the right key.
		if matches!(publication, Publication::Append { .. }) {
			let thread = Self::read_run(tx, run_id).await?.thread_id;
			crate::apps::identity::services::run_inputs::guard_thread(tx, thread).await?;
		}
		// Admissions of one Run queue on its inbox head, not its Run row.
		let run = Self::inbox_receiver(tx, run_id).await?;
		if let Some(previous) = Self::objects()
			.filter(Self::field_run_id().eq(run_id))
			.filter(Self::field_idempotency_key().eq(key))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
		{
			let mut stored = previous.message_id;
			// The delivery proof reads this ID, so a row that lost it proves nothing until
			// the same message is bound to it again.
			if stored.is_none()
				&& previous.content == content
				&& let Publication::Team(message) = publication
			{
				Self::bind_message(tx, run_id, key, message).await?;
				stored = Some(message);
			}
			let has_media = match stored {
				Some(message) => {
					crate::apps::workspaces::models::ChannelAttachment::has_media_in(tx, message)
						.await?
				}
				None => false,
			};
			return if previous.content == content && has_media == media {
				Ok(true)
			} else {
				Err(Error::Conflict("run message idempotency key reused".into()))
			};
		}
		let task_terminal = Task::objects()
			.filter(Task::field_id().eq(run.task_id))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.first()
			.is_some_and(|task| {
				matches!(
					task.status,
					TaskStatus::Completed
						| TaskStatus::Failed
						| TaskStatus::Cancelled
						| TaskStatus::Abandoned
				)
			});
		require_admission(
			&run,
			task_terminal,
			run.ledger_worker_ready,
			run.lease_owner.is_some(),
		)?;
		if !run.ledger_worker_ready {
			// Only Runs created before the input ledger lack the flag; current
			// servers create every Run ready. Writing it needs the Run row,
			// which a sender holding the inbox head must not wait for: the
			// worker takes the Run row first and the head second (#1847).
			Self::locked_run_with(tx, run_id, true).await?;
			lock_order::execute_update_for_mode(
				tx,
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(run_id)],
				LockMode::NoKeyUpdate,
				false,
				|update| {
					update
						.value_expr(Alias::new("ledger_worker_ready"), Expr::value(true))
						.and_where(Expr::col("id").eq(Expr::value(run_id)));
				},
			)
			.await?;
		}
		let (_, used) = Self::with_budget(tx, &run, limit).await?;
		let reference_only = used.saturating_add(input_size(sender, content)) > limit;
		if reference_only {
			match publication {
				Publication::Team(message) | Publication::TopologyRequest(message)
					if reference_size(sender, message) <= limit => {}
				Publication::Team(_) => {
					return Err(Error::RecipientInputLimit(format!(
						"Recipient Run {run_id} cannot fit a team message reference. Retain the source result and retry with a recipient that has enough input capacity."
					)));
				}
				_ => {
					return Err(Error::Invalid(
						"run messages exceed the selected model's input limit".into(),
					));
				}
			}
		}
		let local = run.is_local(node);
		let message_id = match publication {
			Publication::Team(id) => Some(id),
			Publication::Existing(id) | Publication::TopologyRequest(id) => local.then_some(id),
			Publication::Append { .. } => None,
		};
		// orm-query-exception: derive the tenant by subquery and omit the generated sequence.
		let (sql, values) = Query::insert()
			.into_table(Alias::new("run_inputs"))
			.columns([
				Alias::new("run_id"),
				Alias::new("sender"),
				Alias::new("content"),
				Alias::new("idempotency_key"),
				Alias::new("message_id"),
				Alias::new("reference_only"),
				Alias::new("tenant"),
			])
			.values_expr(vec![
				IntoValue::into_value(run_id).into(),
				IntoValue::into_value(sender).into(),
				IntoValue::into_value(content).into(),
				IntoValue::into_value(key).into(),
				message_id.map_or_else(Expr::default, Expr::value).into(),
				IntoValue::into_value(reference_only).into(),
				crate::database::scope::tenant_of("task_executions", "id", run_id),
			])
			.expect("one value per column")
			.build(PostgresQueryBuilder);
		let inserted = tx.execute(&sql, convert_values(values)).await?;
		if message_id.is_some() && inserted.rows_affected != 1 {
			return Err(Error::Conflict("run input message binding changed".into()));
		}
		if local && let Publication::Append { publisher } = publication {
			let message = crate::apps::workspaces::models::Message::publish_message(
				tx,
				crate::apps::workspaces::models::NewMessage {
					thread: run.thread_id,
					sender,
					content,
					key: Some(key),
					publisher,
					cause: None,
				},
				aidash_domain::provenance::Audience::Run(run_id),
			)
			.await?;
			Self::bind_message(tx, run_id, key, message.id).await?;
		}
		Ok(false)
	}
	/// Commit an authenticated Background result as an input. The run_inputs
	/// trigger schedules activation, and the operation update shares this transaction.
	pub(crate) async fn admit_background_exit(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run_id: Uuid,
		operation: Uuid,
		notice: &serde_json::Value,
	) -> Result<()> {
		let run = match Self::inbox_receiver(tx, run_id).await {
			Ok(run) => run,
			Err(Error::NotFound(_)) => return Ok(()),
			Err(error) => return Err(error),
		};
		if closing(&run) {
			return Ok(());
		}
		let task = Task::objects()
			.filter(Task::field_id().eq(run.task_id))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop();
		if task.is_none() && run.is_local(node)
			|| task.is_some_and(|task| {
				matches!(
					task.status,
					TaskStatus::Completed
						| TaskStatus::Failed
						| TaskStatus::Cancelled
						| TaskStatus::Abandoned
				)
			}) {
			return Ok(());
		}
		// The controller bounds the notice before it reaches the ledger. Like
		// other execution results, it uses the normal context assembly limits.
		// What the command printed is not the Node's record of how it ended.
		let mut record = notice.clone();
		let output = record
			.as_object_mut()
			.and_then(|fields| fields.remove("output_tail"));
		let mut texts = vec![
			PodNotice::BackgroundExit { operation }.into(),
			NoticeText::records(record.to_string()),
		];
		if let Some(output) = output.as_ref().and_then(serde_json::Value::as_str) {
			texts.push(NoticeText::process(output));
		}
		let content = render_texts(&texts);
		Self::admit_with_media(
			tx,
			node,
			run_id,
			(
				"aidash:background",
				&content,
				&format!("{BACKGROUND_EXIT_PREFIX}{operation}"),
			),
			usize::MAX,
			false,
			Publication::Append {
				publisher: Publisher::System,
			},
		)
		.await
		.map(|_| ())
	}

	pub(crate) async fn admit(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()> {
		Self::admit_with_media(
			tx,
			node,
			run,
			(sender, content, key),
			limit,
			false,
			Publication::Append {
				publisher: Publisher::Person,
			},
		)
		.await
		.map(|_| ())
	}
	/// Deliver the message already published by the Thread composer in this
	/// transaction. Its attachments and citations stay on that same record.
	pub(crate) async fn admit_channel_message(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run: &RunContract,
		message: &MessageContract,
		(media, continuation): (bool, bool),
		limit: usize,
	) -> Result<()> {
		if run.thread_id != message.thread_id || !run.is_local(node) {
			return Err(Error::Conflict(
				"execution cannot accept this Thread message".into(),
			));
		}
		let prefix = if continuation {
			aidash_domain::run_input::THREAD_CONTINUATION_PREFIX
		} else {
			aidash_domain::run_input::CHANNEL_MESSAGE_PREFIX
		};
		let key = format!("{prefix}{}", message.id);
		crate::apps::identity::services::run_inputs::publish(
			tx,
			message.thread_id,
			&aidash_domain::provenance::Publication {
				content: aidash_domain::provenance::Content::new(
					aidash_domain::provenance::ContentKind::Message,
					message.id,
				),
				producer: message.run_id,
				audience: aidash_domain::provenance::Audience::Run(run.id),
				subnode_handoff: false,
			},
		)
		.await?;
		Self::admit_with_media(
			tx,
			node,
			run.id,
			(&message.sender, &message.content, &key),
			limit,
			media,
			Publication::Existing(message.id),
		)
		.await?;
		Ok(())
	}

	/// Graph edits already have a durable, person-authored Thread record.
	/// When inline space runs out, require the Conductor to read that record
	/// before completing. Keep the normal channel key and sender for replay.
	pub(crate) async fn admit_topology_request(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run: &RunContract,
		message: &MessageContract,
		limit: usize,
	) -> Result<()> {
		if run.thread_id != message.thread_id
			|| !run.is_local(node)
			|| run.agent_id != aidash_domain::tool::conductor::ID
			|| message.run_id.is_some()
		{
			return Err(Error::Conflict(
				"execution cannot accept this Topology Request".into(),
			));
		}
		let key = format!(
			"{}{}",
			aidash_domain::run_input::CHANNEL_MESSAGE_PREFIX,
			message.id
		);
		Self::admit_with_media(
			tx,
			node,
			run.id,
			(&message.sender, &message.content, &key),
			limit,
			false,
			Publication::TopologyRequest(message.id),
		)
		.await?;
		Ok(())
	}

	/// Admit what another Run writes to `run`. Its copy in `run`'s Thread names
	/// the writing Run, as that Run's own messages do.
	pub(crate) async fn team_message(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run: Uuid,
		message: &MessageContract,
		key: &str,
		limit: usize,
	) -> Result<()> {
		let media =
			crate::apps::workspaces::models::ChannelAttachment::has_media_in(tx, message.id)
				.await?;
		Self::admit_with_media(
			tx,
			node,
			run,
			(&message.sender, &message.content, key),
			limit,
			media,
			Publication::Team(message.id),
		)
		.await?;
		Ok(())
	}

	pub(crate) fn plan_input_key(message: Uuid) -> String {
		format!("{CONFIRMED_PLAN_INPUT_PREFIX}{message}")
	}

	pub(super) fn delivered_inputs(run: Uuid) -> reinhardt::query::SelectStatement {
		use reinhardt::query::JoinType;
		Query::select()
			.from(Alias::new("run_inputs"))
			.join(
				JoinType::InnerJoin,
				Alias::new("messages"),
				Expr::col((Alias::new("run_inputs"), Alias::new("message_id")))
					.equals((Alias::new("messages"), Alias::new("id"))),
			)
			.and_where(Expr::col(("run_inputs", "run_id")).eq(Expr::value(run)))
			.cond_where(
				Condition::any()
					.add(
						Expr::col(("run_inputs", "idempotency_key"))
							.like(format!("{CONFIRMED_PLAN_INPUT_PREFIX}%")),
					)
					.add(
						Expr::col(("run_inputs", "idempotency_key"))
							.like(format!("{TEAM_NOTICE_PREFIX}%{TEAM_FILE_EXCHANGE_SUFFIX}")),
					)
					// An Ask sent again is the asker's own post, in the asker's Thread.
					.add(
						Expr::col(("run_inputs", "idempotency_key"))
							.like(format!("{TEAM_NOTICE_PREFIX}{EXTERNAL_ASK_AGAIN_KEY}:%")),
					),
			)
			.to_owned()
	}

	pub(crate) async fn delivered_input_thread(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Option<Uuid>> {
		let mut query = Self::delivered_inputs(run);
		match kind {
			"message" => query.and_where(Expr::col(("messages", "id")).eq(Expr::value(id))),
			"attachment" => query.and_where(Expr::exists(
				Query::select()
					.expr(Expr::val(1))
					.from("channel_attachments")
					.and_where(Expr::col(("channel_attachments", "id")).eq(Expr::value(id)))
					.and_where(
						Expr::col(("channel_attachments", "message_id")).equals(("messages", "id")),
					)
					.and_where(
						Expr::col(("channel_attachments", "thread_id"))
							.equals(("messages", "thread_id")),
					)
					.to_owned(),
			)),
			_ => return Ok(None),
		};
		crate::database::native::query_scalar(
			&query
				.column(("messages", "thread_id"))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await
	}

	/// File publications, team notices and messages from another Work Queue
	pub(crate) async fn admit_from_run(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run: Uuid,
		publisher: Uuid,
		input: (&str, &str, &str),
		limit: usize,
	) -> Result<()> {
		Self::admit_with_media(
			tx,
			node,
			run,
			input,
			limit,
			false,
			Publication::Append {
				publisher: Publisher::Run(publisher),
			},
		)
		.await
		.map(|_| ())
	}
	/// The Thread of `run` and the message bound to its input `key`, if the
	/// message was written locally.
	pub(crate) async fn local_message_of(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
	) -> Result<Option<(Uuid, Uuid)>> {
		// The admission before this already holds the inbox head. Waiting for
		// the Run row here would hold a sender behind the receiver's worker
		// (#1847, #1906).
		let run = Self::read_run(tx, run).await?;
		let input = Self::for_run(tx, run.id)
			.await?
			.into_iter()
			.find(|input| input.idempotency_key == key);
		Ok(input
			.and_then(|input| input.message_id)
			.map(|message| (run.thread_id, message)))
	}
	pub(crate) async fn admit_media(
		tx: &mut dyn TransactionExecutor,
		node: &str,
		run: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<(bool, InputContract)> {
		let existing = Self::admit_with_media(
			tx,
			node,
			run,
			(sender, content, key),
			limit,
			true,
			Publication::Append {
				publisher: Publisher::Person,
			},
		)
		.await?;
		let input = Self::for_run(tx, run)
			.await?
			.into_iter()
			.find(|input| input.idempotency_key == key)
			.ok_or_else(|| Error::NotFound("run input".into()))?;
		Ok((existing, input))
	}

	pub(crate) async fn import_history(
		tx: &mut dyn TransactionExecutor,
		run_id: Uuid,
		messages: &[(String, MessageContract)],
		limit: usize,
	) -> Result<()> {
		if messages.is_empty() {
			return Ok(());
		}
		// Hold the inbox head across the entire history batch and new admission.
		let run = Self::inbox_receiver(tx, run_id).await?;
		for (key, message) in messages {
			let (inputs, used) = Self::with_budget(tx, &run, limit).await?;
			let previous = inputs.iter().find(|input| input.idempotency_key == *key);
			if previous.is_none() && closing(&run) {
				return Err(Error::Conflict(
					"historical run message arrived after finalization".into(),
				));
			}
			let reference_only = previous.is_none()
				&& used.saturating_add(input_size(&message.sender, &message.content)) > limit;
			if previous.is_none()
				&& reference_only
				&& reference_size(&message.sender, message.id) > limit
			{
				return Err(Error::RecipientInputLimit(
					"historical run message reference exceeds the selected model's input limit"
						.into(),
				));
			}
			let (sql, values) = Query::insert()
				.into_table(Alias::new("run_inputs"))
				.columns([
					Alias::new("run_id"),
					Alias::new("sender"),
					Alias::new("content"),
					Alias::new("idempotency_key"),
					Alias::new("message_id"),
					Alias::new("reference_only"),
					Alias::new("tenant"),
				])
				.values_expr(vec![
					IntoValue::into_value(run_id).into(),
					IntoValue::into_value(&message.sender).into(),
					IntoValue::into_value(&message.content).into(),
					IntoValue::into_value(key).into(),
					IntoValue::into_value(message.id).into(),
					IntoValue::into_value(reference_only).into(),
					crate::database::scope::tenant_of("task_executions", "id", run_id),
				])
				.expect("one value per column")
				.on_conflict(
					OnConflict::columns([Alias::new("run_id"), Alias::new("idempotency_key")])
						.do_nothing()
						.to_owned(),
				)
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
			let existing = Self::objects()
				.filter(Self::field_run_id().eq(run_id))
				.filter(Self::field_idempotency_key().eq(key.as_str()))
				.all_with_executor(tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or_else(|| Error::NotFound("run input".into()))?;
			if existing.content != message.content {
				return Err(Error::Conflict("historical run message key reused".into()));
			}
			Self::bind_message(tx, run_id, key, message.id).await?;
		}
		Ok(())
	}

	pub(crate) async fn bind_message(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
		message: Uuid,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("run_inputs"))
			.value_expr(Alias::new("message_id"), Expr::value(message))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.and_where(
				Condition::any()
					.add(Expr::col("message_id").is_null())
					.add(Expr::col("message_id").eq(Expr::value(message))),
			)
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Conflict("run input message binding changed".into()));
		}
		Ok(())
	}
}

use reinhardt::query::IntoValue;

impl RunInput {
	pub(crate) async fn bind_ask_delivery(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
		data: serde_json::Value,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("run_inputs"))
			.value_expr(Alias::new("ask_delivery"), Expr::value(data.clone()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.and_where(Expr::col("message_id").is_not_null())
			.and_where(
				Condition::any()
					.add(Expr::col("ask_delivery").is_null())
					.add(Expr::col("ask_delivery").eq(Expr::value(data))),
			)
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Conflict("Ask delivery changed".into()));
		}
		Ok(())
	}
	pub(crate) async fn ask_deliveries(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Vec<(String, Option<serde_json::Value>, Uuid)>> {
		Ok(Self::objects()
			.filter(Self::field_run_id().eq(run))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.filter(|r| {
				r.ask_delivery.is_some() || r.idempotency_key.starts_with(TEAM_NOTICE_PREFIX)
			})
			.filter_map(|r| {
				let message = r.message_id?;
				Some((r.idempotency_key, r.ask_delivery.map(|v| v.0), message))
			})
			.collect())
	}
}
