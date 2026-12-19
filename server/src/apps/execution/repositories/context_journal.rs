//! Context Journal persistence: the append-only original events behind the
//! lossy `runs.context` projection, and lease-fenced Compaction Attempts.
use crate::apps::execution::models::context_journal::RunContextJournal;
use crate::{Error, Result, database::native, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	Run,
	context::{
		Context, HistoryEntry,
		recovery::{
			Attempt, Outcome, Settlement, SummaryAllowance, SummaryBlock, SummaryExhaustion,
			SummaryScope,
		},
	},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	UpdateStatement,
};
use uuid::Uuid;

mod archive;
mod erasure;
mod retention;

/// A Subnode Run's cross-Run access is limited to the range handed to its
/// originating Task, including work delegated by its members.
async fn handed_grant(
	store: &Store,
	scope: &TenancyScope,
	access: &mut crate::apps::identity::services::access::Access,
	reader: &Run,
) -> Result<Option<(Uuid, Option<aidash_domain::subnodes::JournalRange>)>> {
	let row = native::query(
		&Query::select()
			.columns(["id", "creator_run_id", "state"].map(Alias::new))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("thread_id").eq(Expr::value(reader.thread_id)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx.native_mut())
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let subnode: Uuid = row.try_get("id")?;
	let creator: Uuid = row.try_get("creator_run_id")?;
	let state: String = row.try_get("state")?;
	if state != "active" {
		return Ok(Some((creator, None)));
	}
	let members: i64 = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("subnode_members"))
			.and_where(Expr::col("subnode_id").eq(Expr::value(subnode)))
			.and_where(Expr::col("agent_id").eq(Expr::value(&reader.agent_id)))
			.and_where(Expr::col("agent_version").eq(Expr::value(&reader.agent_version)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx.native_mut())
	.await?;
	if members != 1 {
		return Ok(Some((creator, None)));
	}
	let mut task = reader.task_id;
	let mut visited = std::collections::BTreeSet::new();
	while visited.insert(task) {
		let row = native::query(
			&Query::select()
				.column(Alias::new("journal_range"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task)))
				.and_where(Expr::col("thread_id").eq(Expr::value(reader.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx.native_mut())
		.await?;
		let Some(row) = row else {
			return Ok(Some((creator, None)));
		};
		let saved: Option<serde_json::Value> = row.try_get("journal_range")?;
		let source: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("source_run_id"))
				.from(Alias::new("authorization_task_origins"))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx.native_mut())
		.await?;
		let Some(source) = source else {
			return Ok(Some((creator, None)));
		};
		if source == creator {
			let grant: Option<aidash_domain::subnodes::JournalRange> =
				saved.map(serde_json::from_value).transpose()?;
			return Ok(Some((creator, grant)));
		}
		let parent = store.run(scope, source).await?;
		if parent.thread_id != reader.thread_id {
			return Ok(Some((creator, None)));
		}
		task = parent.task_id;
	}
	Ok(Some((creator, None)))
}

pub(crate) async fn handed_to_run(
	store: &Store,
	scope: &TenancyScope,
	run: &Run,
) -> Result<Option<(Uuid, aidash_domain::subnodes::JournalRange)>> {
	// Cross-Run handoffs are local Subnode grants. A foreign Run has no local
	// execution grant, and must not inspect another Run's Journal here.
	if !run.is_local(store.deployment.as_str()) {
		return Ok(None);
	}
	let mut access =
		crate::apps::identity::services::execution::access_for_run(store, &run.metadata(), true)
			.await?
			.ok_or(Error::Forbidden)?;
	let result = handed_grant(store, scope, &mut access, run)
		.await
		.map(|grant| grant.and_then(|(creator, range)| range.map(|range| (creator, range))));
	access.finish(result).await
}

#[async_trait::async_trait]
impl aidash_application::ports::journal_export::JournalSource for Store {
	async fn snapshot(
		&self,
		scope: &TenancyScope,
		reader_run: Uuid,
		target_run: Uuid,
		range: Option<(u64, u64)>,
	) -> aidash_application::Result<aidash_application::ports::journal_export::JournalSnapshot> {
		use aidash_application::ports::journal_export::snapshot_from_lines;
		if range.is_some_and(|(from, through)| from > through || through > i64::MAX as u64) {
			return Err(aidash_application::Error::Invalid(
				"invalid journal range".into(),
			));
		}
		let lines = match self.export(scope, reader_run, target_run, None).await {
			Ok(lines) => lines,
			Err(aidash_application::Error::Forbidden)
				if reader_run != target_run && range.is_some() =>
			{
				self.export(scope, reader_run, target_run, range).await?
			}
			Err(error) => return Err(error),
		};
		Ok(snapshot_from_lines(lines, range))
	}
	async fn export(
		&self,
		scope: &TenancyScope,
		reader_run: Uuid,
		target_run: Uuid,
		range: Option<(u64, u64)>,
	) -> aidash_application::Result<Vec<aidash_domain::context::journal_export::JournalLine>> {
		let (from, through) = range.unwrap_or((0, i64::MAX as u64));
		if from > through || through > i64::MAX as u64 {
			return Err(aidash_application::Error::Invalid(
				"invalid journal range".into(),
			));
		}
		let reader = self.run(scope, reader_run).await?;
		// A Run executing away from its Home has no local execution grant: its
		// worker runs under the receiver lease and reads only its own Journal.
		// Cross-Run reads stay with local Runs, where they are authorized.
		if !reader.is_local(self.deployment.as_str()) {
			if reader_run != target_run {
				return Err(aidash_application::Error::Forbidden);
			}
			return Ok(self
				.context_journal(scope, target_run, from, through)
				.await?
				.iter()
				.map(Into::into)
				.collect());
		}
		let mut access = crate::apps::identity::services::execution::access_for_run(
			self,
			&reader.metadata(),
			true,
		)
		.await?
		.ok_or(aidash_application::Error::Forbidden)?;
		let result: Result<Vec<_>> = async {
			if reader_run != target_run {
				if let Some((creator, grant)) =
					handed_grant(self, scope, &mut access, &reader).await?
				{
					let granted = creator == target_run
						&& grant.zip(range).is_some_and(|(grant, (from, through))| {
							from >= grant.from_seq && through <= grant.through_seq
						});
					if !granted {
						return Err(Error::Forbidden);
					}
					return Ok(self
						.context_journal(scope, target_run, from, through)
						.await?
						.iter()
						.map(Into::into)
						.collect());
				}
				let target = self.run(scope, target_run).await.map_err(|error| {
					match error {
					Error::NotFound(kind) if kind == "run" => Error::Invalid(
						"Journal run not found. Check run_id, or omit it to search this Run's Journal.".into(),
					),
					other => other,
				}
				})?;
				if !access.run_visible(target.metadata()).await? {
					return Err(Error::Forbidden);
				}
				let mut tx = access
					.journal_pool()
					.begin(&access.tenancy()?)
					.await?
					.into_executor()
					.await?;
				crate::apps::identity::models::AuthorizationRunRead::record_sources(
					tx.as_mut(),
					reader_run,
					target.thread_id,
					&[("run".into(), target_run)],
				)
				.await?;
				tx.commit().await?;
			}
			// A terminal Run no longer has active-worker authority for
			// its own archive. Recheck run.read and all current dependencies.
			let entries = if reader_run == target_run && !reader.phase().is_terminal() {
				self.context_journal(scope, target_run, from, through)
					.await?
			} else {
				if reader_run == target_run && !access.run_visible(reader.metadata()).await? {
					return Err(Error::Forbidden);
				}
				self.authorized_journal(scope, target_run, from, through)
					.await?
			};
			Ok(entries.iter().map(Into::into).collect())
		}
		.await;
		access.finish(result).await.map_err(Into::into)
	}
}

pub(crate) const EVENTS: &str = "run_context_events";

pub(crate) async fn has_memory_notice(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<bool> {
	let notice = native::query(
		&Query::select()
			.column(Alias::new("seq"))
			.from(Alias::new(EVENTS))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("event").binary(
				reinhardt::query::BinOper::PgOperator(reinhardt::query::types::PgBinOper::Contains),
				Expr::value(serde_json::json!({"kind":"memory_deletion_notice"})),
			))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	Ok(notice.is_some())
}
const ATTEMPTS: &str = "context_compaction_attempts";

fn signed(value: u64) -> Result<i64> {
	i64::try_from(value).map_err(|_| Error::Invalid("context journal value is out of range".into()))
}

fn outcome(outcome: Outcome) -> &'static str {
	match outcome {
		Outcome::Adopted => "adopted",
		Outcome::Insufficient => "insufficient",
		Outcome::Unavailable => "unavailable",
		Outcome::Invalid => "invalid",
		Outcome::Unauthorized => "unauthorized",
		Outcome::Abandoned => "abandoned",
	}
}

/// Highest journaled sequence of `run`, or 0 before its first entry.
async fn head(tx: &mut native::Transaction, run: Uuid) -> Result<u64> {
	// journal_advance updates this row once per INSERT, in this transaction.
	let head = RunContextJournal::require_events(&mut **tx, run, LockType::NoKeyUpdate).await?;
	u64::try_from(head).map_err(|_| Error::Invalid("context journal head is negative".into()))
}

/// Journal every projection entry newer than the persisted head. Runs in the
/// transaction that writes `runs.context`, after its lease-fenced row update.
pub(crate) async fn append(
	tx: &mut native::Transaction,
	run: Uuid,
	context: &Context,
) -> Result<()> {
	let persisted = head(tx, run).await?;
	if persisted > 0 {
		use crate::apps::execution::models::context_journal::{json_field, json_text};
		let legacy: Option<i64> = native::query_scalar(
			&Query::select()
				.column(Alias::new("seq"))
				.from(Alias::new(EVENTS))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(
					json_text(
						Expr::from(json_field(Expr::col(Alias::new("event")), "result")),
						"contract",
					)
					// The former research contract; a journal written before #987
					// held results inline under it.
					.eq(Expr::value("aidash.research/1")),
				)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if legacy.is_some() {
			return Err(Error::Invalid(
				"legacy inline Research journal requires a development database reset".into(),
			));
		}
	}
	let mut insert = Query::insert();
	insert
		.into_table(Alias::new(EVENTS))
		.columns(["run_id", "seq", "origin", "event", "digest", "tenant"].map(Alias::new));
	let mut pending = false;
	for entry in context.unjournaled(persisted) {
		let event = entry.durable_event();
		let digest = aidash_domain::registry::rules::digest(&event);
		let origin = if entry.seq <= context.journal.imported_through {
			"imported"
		} else {
			"appended"
		};
		insert
			.values_expr(vec![
				Expr::value(run).into(),
				Expr::value(signed(entry.seq)?).into(),
				Expr::value(origin).into(),
				Expr::value(event).into(),
				Expr::value(digest).into(),
				crate::database::scope::tenant_of("task_executions", "id", run),
			])
			.expect("one value per column");
		pending = true;
	}
	if pending {
		native::query(&insert.to_string(PostgresQueryBuilder))
			.execute(&mut **tx)
			.await?;
	}
	Ok(())
}

/// Reconstruct the allowance under the same Run lock as the reservation.
/// Progress may be pruned, but accepted attempt headers are durable. A
/// model_call_id identifies a subsidiary Model Call, never an ordinary step.
async fn summary_block(
	tx: &mut native::Transaction,
	run: &Run,
	attempt: &Attempt,
	allowance: SummaryAllowance,
) -> Result<Option<SummaryBlock>> {
	let mut charges = Query::select();
	charges
		.expr(Expr::cust("COUNT(*)"))
		.from(Alias::new(ATTEMPTS))
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("stage").eq(Expr::value(attempt.stage.label())));
	if allowance.scope == SummaryScope::UntilAccepted {
		let accepted: Option<chrono::DateTime<chrono::Utc>> = native::query_scalar(
			&Query::select()
				.column(Alias::new("finished_at"))
				.from(Alias::new("inference_attempts"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(Expr::col("model_call_id").is_null())
				.and_where(Expr::col("outcome").eq("accepted"))
				.and_where(Expr::col("finished_at").is_not_null())
				.order_by(Alias::new("finished_at"), Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if let Some(boundary) = accepted {
			charges.and_where(Expr::col("created_at").gte(Expr::value(boundary)));
		}
		// NULL is historical uncertainty. Only a closed, explicitly false
		// attempt proves the reservation can be released.
		charges.and_where(
			Expr::col("provider_dispatched")
				.eq(true)
				.or(Expr::col("provider_dispatched").is_null())
				.or(Expr::col("outcome").is_null()),
		);
	}
	let spent: i64 = native::query_scalar(&charges.to_string(PostgresQueryBuilder))
		.scalar_one(&mut **tx)
		.await?;
	let used = u64::try_from(spent).map_err(|_| Error::Invalid("negative summary count".into()))?;
	if allowance.permits(used, run.recovery.manual_summary) {
		return Ok(None);
	}
	let saved: Option<i64> = native::query_scalar(
		&Query::select()
			.expr(Expr::col("before_tokens").sub(Expr::col("after_tokens")))
			.from(Alias::new(ATTEMPTS))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("stage").eq("summary"))
			.and_where(Expr::col("outcome").eq(outcome(Outcome::Adopted)))
			.and_where(Expr::col("after_tokens").is_not_null())
			.order_by(Alias::new("settled_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(Some(SummaryBlock {
		details: SummaryExhaustion {
			pause_id: uuid::Uuid::new_v4(),
			scope: allowance.scope,
			used,
			limit: allowance.limit,
			last_reduction_tokens: saved.and_then(|n| u64::try_from(n).ok()),
			// The harness knows the final window, including all reservations.
			needed_tokens: 0,
		},
		retry_through: None,
	}))
}

/// Settle every unsettled attempt of `run` as abandoned.
pub(crate) fn abandon_open(run: Uuid) -> UpdateStatement {
	Query::update()
		.table(Alias::new(ATTEMPTS))
		.value(Alias::new("outcome"), outcome(Outcome::Abandoned))
		.value_expr(Alias::new("settled_at"), Expr::current_timestamp())
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("outcome").is_null())
		.to_owned()
}

/// Lock the Run row while `worker` still holds its lease. `FOR NO KEY UPDATE`
/// excludes every other writer of the row as `FOR UPDATE` did, but not a
/// `FOR KEY SHARE` reader such as a foreign key check of `memory_document_reads` or
/// a memory evidence check, which waited on this Run's own memory work and
/// hung the Run (#1121).
async fn fence(tx: &mut native::Transaction, run: Uuid, worker: Uuid) -> Result<()> {
	if crate::apps::execution::models::Run::hold_worker_lease(tx.as_mut(), run, worker).await? {
		Ok(())
	} else {
		Err(Error::Conflict("worker lease lost".into()))
	}
}

/// Settle `attempt` only while it is open; returns whether it was.
async fn settle(
	tx: &mut native::Transaction,
	run: Uuid,
	attempt: Uuid,
	settlement: &Settlement,
) -> Result<bool> {
	let after_tokens = settlement.after_tokens.map(signed).transpose()?;
	let settled = native::query(
		&Query::update()
			.table(Alias::new(ATTEMPTS))
			.value(Alias::new("outcome"), outcome(settlement.outcome))
			.value(Alias::new("reason"), settlement.reason.clone())
			.value(
				Alias::new("candidate_digest"),
				settlement.candidate_digest.clone(),
			)
			.value(Alias::new("after_tokens"), after_tokens)
			.value_expr(Alias::new("settled_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(attempt)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("outcome").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(settled.rows_affected() == 1)
}

impl Store {
	async fn authorized_journal(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<HistoryEntry>> {
		let mut tx = self.pool.begin(scope).await?;
		if let Some(entries) = self.archived_entries(&mut *tx, run).await? {
			tx.commit().await?;
			return Ok(entries
				.into_iter()
				.filter(|e| (from..=through).contains(&e.seq))
				.collect());
		}
		self.read_events(tx, run, from, through).await
	}

	/// Original journal entries of `run` with `from <= seq <= through`, in order.
	pub(crate) async fn context_journal(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<HistoryEntry>> {
		let tx = self.pool.begin(scope).await?;
		self.read_events(tx, run, from, through).await
	}

	async fn read_events(
		&self,
		mut tx: native::Transaction,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<HistoryEntry>> {
		RunContextJournal::require_events(&mut *tx, run, LockType::Share).await?;
		let rows = native::query(
			&Query::select()
				.columns(["seq", "event", "digest"].map(Alias::new))
				.from(Alias::new(EVENTS))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("seq").gte(Expr::value(signed(from)?)))
				.and_where(Expr::col("seq").lte(Expr::value(signed(through)?)))
				.order_by(Alias::new("seq"), Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		tx.commit().await?;
		let mut entries = Vec::with_capacity(rows.len());
		for row in rows {
			let seq: i64 = row.try_get("seq")?;
			let event: serde_json::Value = row.try_get("event")?;
			let digest: String = row.try_get("digest")?;
			if aidash_domain::registry::rules::digest(&event) != digest {
				return Err(Error::Invalid(
					"Context Journal event digest mismatch".into(),
				));
			}
			if event["result"]["contract"] == "aidash.research/1" {
				return Err(Error::Invalid(
					"legacy inline Research journal requires a development database reset".into(),
				));
			}
			entries.push(HistoryEntry::new(
				u64::try_from(seq)
					.map_err(|_| Error::Invalid("context journal sequence is negative".into()))?,
				serde_json::from_value(event)?,
			));
		}
		Ok(entries)
	}

	/// Journal saved projection entries the journal lacks, under the lease and
	/// without saving the Run, so imported history survives later pruning.
	pub(crate) async fn journal_context(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
	) -> Result<()> {
		let mut tx = self.pool.begin(scope).await?;
		fence(&mut tx, run.id, worker).await?;
		append(&mut tx, run.id, &run.context).await?;
		tx.commit().await
	}

	/// Record a Compaction Attempt before provider I/O. Earlier unsettled
	/// attempts are abandoned even when the stage budget is already spent.
	pub(crate) async fn begin_compaction(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		attempt: &Attempt,
		allowance: SummaryAllowance,
	) -> Result<()> {
		if attempt.run_id != run.id {
			return Err(Error::Invalid(
				"compaction attempt belongs to another Run".into(),
			));
		}
		let mut tx = self.pool.begin(scope).await?;
		fence(&mut tx, run.id, worker).await?;
		native::query(&abandon_open(run.id).to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await?;
		if let Some(block) = summary_block(&mut tx, run, attempt, allowance).await? {
			tx.commit().await?;
			return Err(Error::SummaryExhausted(block));
		}
		native::query(
			&Query::insert()
				.into_table(Alias::new(ATTEMPTS))
				.columns(
					[
						"id",
						"run_id",
						"stage",
						"provider_dispatched",
						"policy_version",
						"provider",
						"source_from_seq",
						"source_through_seq",
						"base_revision",
						"observed_input_seq",
						"before_tokens",
						"tenant",
					]
					.map(Alias::new),
				)
				.values_expr(vec![
					Expr::value(attempt.id).into(),
					Expr::value(run.id).into(),
					Expr::value(attempt.stage.label()).into(),
					// Other stages use their own provider journals; this flag attests
					// only Summary I/O, whose Usage Record shares this attempt ID.
					Expr::value(
						(attempt.stage == aidash_domain::context::recovery::Stage::Summary)
							.then_some(false),
					)
					.into(),
					Expr::value(attempt.policy_version.as_str()).into(),
					Expr::value(attempt.provider.as_str()).into(),
					Expr::value(signed(attempt.source_from_seq)?).into(),
					Expr::value(signed(attempt.source_through_seq)?).into(),
					Expr::value(attempt.base_revision).into(),
					Expr::value(attempt.observed_input_seq).into(),
					Expr::value(signed(attempt.before_tokens)?).into(),
					crate::database::scope::tenant_of("task_executions", "id", run.id),
				])
				.expect("one value per column")
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		tx.commit().await
	}

	/// Settle an attempt that leaves the saved projection unchanged. An attempt
	/// already settled elsewhere, such as by lease recovery, stays as recorded.
	pub(crate) async fn settle_compaction(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		attempt: Uuid,
		settlement: &Settlement,
	) -> Result<()> {
		if settlement.outcome == Outcome::Adopted {
			return Err(Error::Invalid(
				"an adopted attempt settles only with its Run save".into(),
			));
		}
		let mut tx = self.pool.begin(scope).await?;
		fence(&mut tx, run.id, worker).await?;
		settle(&mut tx, run.id, attempt, settlement).await?;
		tx.commit().await
	}

	/// Save the adopted projection and mark its attempt adopted atomically. A
	pub async fn adopt_compaction(
		&self,
		scope: &TenancyScope,
		run: &Run,
		worker: Uuid,
		attempt: Uuid,
		settlement: &Settlement,
	) -> Result<()> {
		if settlement.outcome != Outcome::Adopted {
			return Err(Error::Invalid(
				"only an adopted settlement changes the Context Projection".into(),
			));
		}
		let mut tx = self.pool.begin(scope).await?;
		// Lock the Run before the attempt, in the order lease recovery uses.
		fence(&mut tx, run.id, worker).await?;
		let through: Option<i64> = native::query_scalar(
			&Query::select()
				.column(Alias::new("source_through_seq"))
				.from(Alias::new(ATTEMPTS))
				.and_where(Expr::col("id").eq(Expr::value(attempt)))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(Expr::col("outcome").is_null())
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let through = through
			.ok_or_else(|| Error::Conflict("compaction attempt is no longer open".into()))?;
		let (_, closed) = self
			.save_run_in(&mut tx, run, worker, "context.compacted")
			.await?;
		if signed(head(&mut tx, run.id).await?)? < through {
			return Err(Error::Conflict(
				"context journal lacks the compacted source range".into(),
			));
		}
		if !settle(&mut tx, run.id, attempt, settlement).await? {
			return Err(Error::Conflict(
				"compaction attempt is no longer open".into(),
			));
		}
		tx.commit().await?;
		super::inference::record_interruptions(&closed);
		Ok(())
	}
}
