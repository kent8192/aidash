//! One Usage Record per Inference Attempt. Reported counts, provider cost and the
//! request estimate stay separate; unknown values stay NULL.
use crate::{Error, Result};
use aidash_domain::provider::usage::{UsageDispatch, UsageOutcome, UsagePurpose};
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Json, Model, execution::convert_values};
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, UpdateStatement,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const DISPATCHED: &str = "dispatched";

#[model(app_label = "execution", table_name = "inference_usage")]
#[derive(Serialize, Deserialize)]
pub struct InferenceUsage {
	#[field(null = true)]
	pub subnode_cost: Option<Json<serde_json::Value>>,
	#[field(primary_key = true, field_type = "uuid")]
	pub attempt_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "inference_usage_run",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict,
		null = true
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field(null = true)]
	pub model_call_id: Option<Uuid>,
	#[field]
	pub lease_token: Uuid,
	#[field]
	pub response_epoch: i64,
	#[field(field_type = "text")]
	pub model_id: String,
	#[field(field_type = "text")]
	pub model_version: String,
	#[field]
	pub projection_version: i32,
	/// The Harness Contract version the Run pinned (#531).
	#[field]
	pub harness_contract: i32,
	/// Physical provider call purpose; auxiliary work never calibrates main inference.
	#[field(field_type = "text")]
	pub purpose: String,
	#[field(field_type = "text", null = true)]
	pub requested_route: Option<String>,
	#[field(null = true)]
	pub provider_identity: Option<Json<serde_json::Value>>,
	#[field(null = true)]
	pub server_tool_use: Option<Json<serde_json::Value>>,
	/// Prompt-free estimates of the same request under separately pinned snapshots.
	#[field(null = true)]
	pub shadow_estimates: Option<Json<serde_json::Value>>,
	#[field(null = true)]
	pub input_tokens: Option<i64>,
	#[field(null = true)]
	pub output_tokens: Option<i64>,
	#[field(null = true)]
	pub cache_read_tokens: Option<i64>,
	#[field(null = true)]
	pub cache_write_tokens: Option<i64>,
	#[field(null = true)]
	pub reasoning_tokens: Option<i64>,
	#[field(null = true)]
	pub cost_nanocredits: Option<i64>,
	#[field(null = true)]
	pub upstream_cost_nanocredits: Option<i64>,
	#[field]
	pub estimated_tokens: i64,
	#[field(field_type = "text")]
	pub estimator: String,
	#[field]
	pub estimator_version: i32,
	#[field(field_type = "text")]
	pub estimate_confidence: String,
	/// The upstream model slug, the calibration key; NULL before #179.
	#[field(field_type = "text", null = true)]
	pub upstream_model: Option<String>,
	/// Serialized request body plus cache-salt reserve, in bytes.
	#[field(null = true)]
	pub byte_basis: Option<i64>,
	/// The output reservation inside `estimated_tokens`.
	#[field(null = true)]
	pub output_reservation: Option<i64>,
	/// The Estimate Snapshot's ratio in parts per million; NULL for bytes.
	#[field(null = true)]
	pub estimate_ratio_ppm: Option<i64>,
	/// A complete outcome becomes a Deployment-wide calibration sample.
	#[field]
	pub calibration_sample: bool,
	/// The Stable Prefix cache identity of a salted request; NULL for Legacy.
	#[field(field_type = "text", null = true)]
	pub cache_identity: Option<String>,
	#[field(field_type = "text")]
	pub outcome: String,
	#[field(field_type = "text", null = true)]
	pub rejection_class: Option<String>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub completed_at: Option<DateTime<Utc>>,
}

/// Counts beyond the database range are unknown rather than clamped.
fn stored(count: Option<u64>) -> Option<i64> {
	count.and_then(|count| i64::try_from(count).ok())
}

impl InferenceUsage {
	/// The caller holds the Run's worker lease. Records the Run left dispatched
	/// of the same purpose belong to a lost lease or crash, so they become unknown
	/// before insertion. Other purposes retain their independent terminal write.
	pub(crate) async fn dispatch(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		dispatch: &UsageDispatch,
	) -> Result<()> {
		Self::abandon(tx, run, None, Some(dispatch.purpose.as_str())).await?;
		let tenant =
			crate::database::scope::parent_tenant(tx, "task_executions", "id", run).await?;
		let model_call = if let Some(call) = &dispatch.model_call {
			use crate::apps::execution::repositories::model_calls;
			let owner = model_calls::Attribution::awake(tx, run).await?;
			Some(
				model_calls::start_run_call(
					tx,
					&owner,
					dispatch.attempt,
					&aidash_domain::registry::EntityRef {
						id: dispatch.model_id.clone(),
						version: dispatch.model_version.clone(),
					},
					call,
				)
				.await?,
			)
		} else {
			None
		};
		Self::insert_dispatch(tx, tenant, Some(run), model_call, dispatch).await?;

		if dispatch.purpose.as_str() == "summary" {
			// Creation of a compaction journal precedes authorization and may
			// finish without I/O. Only this durable dispatch establishes that the
			// provider could incur work; commit it with its Usage Record.
			let (sql, values) = Query::update()
				.table(Alias::new("context_compaction_attempts"))
				.value_expr(Alias::new("provider_dispatched"), Expr::value(true))
				.value_expr(Alias::new("model_call_id"), Expr::value(model_call))
				.and_where(Expr::col("id").eq(Expr::value(dispatch.attempt)))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("stage").eq(Expr::value("summary")))
				.and_where(Expr::col("outcome").is_null())
				.build(PostgresQueryBuilder);
			if tx
				.execute(&sql, convert_values(values))
				.await?
				.rows_affected
				!= 1
			{
				return Err(Error::Conflict(
					"Summary dispatch has no open compaction attempt".into(),
				));
			}
		}
		Ok(())
	}

	async fn attribute_to_subnode(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		dispatch: &UsageDispatch,
	) -> Result<Option<Json<serde_json::Value>>> {
		use crate::database::native;
		// A remote Run can dispatch here while its Task row lives at the Home.
		let row = native::query(
			&Query::select()
				.column(("task_executions", "task_id"))
				.column(("tasks", "work_queue_item_task_id"))
				.from("task_executions")
				.left_join(
					"tasks",
					Expr::col(("tasks", "id"))
						.equals(("task_executions", "task_id"))
						.and(Expr::col(("tasks", "tenant")).equals(("task_executions", "tenant"))),
				)
				.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *tx)
		.await?;
		let task: Uuid = row.try_get("task_id")?;
		let item: Option<Uuid> = row.try_get("work_queue_item_task_id")?;
		let (table, field, id) = match item {
			Some(item) => ("subnode_journal_items", "child_task", item),
			None => ("subnode_journal_participants", "member_task", task),
		};
		let Some(row) = native::query(
			&Query::select()
				.columns(["card", "participant", "subnode"].map(Alias::new))
				.from(Alias::new(table))
				.and_where(Expr::col(field).eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		else {
			return Ok(None);
		};
		let charge = crate::apps::identity::repositories::budgets::charge_of(tx, run)
			.await?
			.ok_or_else(|| {
				Error::Internal("Missing budget owner for Participant dispatch".into())
			})?;
		let cost = aidash_domain::topology::journal::CostAttribution {
			requester: charge.root_subject,
			card: row.try_get("card")?,
			participant: row.try_get("participant")?,
			model: aidash_domain::registry::EntityRef {
				id: dispatch.model_id.clone(),
				version: dispatch.model_version.clone(),
			},
		};
		let mut value = serde_json::to_value(cost)?;
		value["subnode"] = serde_json::json!(row.try_get::<Uuid>("subnode")?);
		if item.is_none() {
			value["member_task"] = serde_json::json!(task);
		}
		Ok(Some(Json(value)))
	}
	pub(crate) async fn insert_dispatch(
		tx: &mut dyn TransactionExecutor,
		tenant: String,
		run: Option<Uuid>,
		model_call: Option<Uuid>,
		dispatch: &UsageDispatch,
	) -> Result<()> {
		let attribution = match run {
			Some(run) => Self::attribute_to_subnode(tx, run, dispatch).await?,
			None => None,
		};
		let record = Self::build()
			.subnode_cost(attribution)
			.tenant(tenant)
			.attempt_id(dispatch.attempt)
			.run_id(run)
			.model_call_id(model_call)
			.lease_token(dispatch.lease)
			.response_epoch(dispatch.response_epoch)
			.model_id(dispatch.model_id.clone())
			.model_version(dispatch.model_version.clone())
			.projection_version(i32::from(dispatch.projection_version))
			.harness_contract(i32::from(dispatch.harness_contract))
			.purpose(dispatch.purpose.as_str().to_owned())
			.requested_route(dispatch.requested_route.clone())
			.provider_identity(None)
			.server_tool_use(None)
			.shadow_estimates(Some(Json(serde_json::to_value(
				&dispatch.shadow_estimates,
			)?)))
			.input_tokens(None)
			.output_tokens(None)
			.cache_read_tokens(None)
			.cache_write_tokens(None)
			.reasoning_tokens(None)
			.cost_nanocredits(None)
			.upstream_cost_nanocredits(None)
			.estimated_tokens(i64::try_from(dispatch.estimate.tokens).unwrap_or(i64::MAX))
			.estimator(dispatch.estimate.estimator.clone())
			.estimator_version(i32::try_from(dispatch.estimate.version).unwrap_or(i32::MAX))
			.estimate_confidence(dispatch.estimate.confidence.as_str().to_owned())
			.upstream_model(Some(dispatch.upstream_model.clone()))
			.byte_basis(stored(Some(dispatch.estimate.byte_basis)))
			.output_reservation(stored(Some(dispatch.estimate.output_reservation)))
			.estimate_ratio_ppm(dispatch.estimate.ratio_ppm.map(i64::from))
			.calibration_sample(dispatch.calibration_sample && dispatch.purpose.as_str() == "main")
			.cache_identity(dispatch.cache_identity.clone())
			.outcome(DISPATCHED.to_owned())
			.rejection_class(None)
			.completed_at(None)
			.finish();
		Self::objects()
			.insert_with_executor(tx, &record)
			.await
			.map_err(FrameworkError::from)?;
		Ok(())
	}

	/// A new lease claim supersedes every other lease's dispatched attempt: its
	/// worker crashed or lost the lease, so the attempt becomes unknown even if
	/// the Run never infers again. A late completion is then no longer written.
	pub(crate) async fn abandon_superseded(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		lease: Uuid,
	) -> Result<()> {
		Self::abandon(tx, run, Some(lease), None).await
	}

	/// A terminal worker save relinquishes the last lease. There will be no
	/// next claim to recover interrupted Run attempts. Keep late-report handling
	/// identical to lease recovery and leave independent auxiliary calls alone.
	pub(crate) async fn abandon_at_end(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
		Self::abandon(tx, run, None, None).await
	}

	fn abandon_update() -> UpdateStatement {
		Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(
				Alias::new("outcome"),
				Expr::value(UsageOutcome::Unknown.as_str()),
			)
			.value_expr(Alias::new("completed_at"), Expr::current_timestamp())
			.value_expr(
				Alias::new("late_report_pending"),
				Expr::col("model_call_id").is_not_null(),
			)
			.and_where(Expr::col("outcome").eq(Expr::value(DISPATCHED)))
			.to_owned()
	}

	/// Make the Run's dispatched attempts unknown, except those of `kept`.
	async fn abandon(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		kept: Option<Uuid>,
		purpose: Option<&str>,
	) -> Result<()> {
		let mut update = Self::abandon_update();
		update
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("purpose").ne(UsagePurpose::Auxiliary.as_str()));
		if let Some(purpose) = purpose {
			update.and_where(Expr::col("purpose").eq(Expr::value(purpose)));
		}
		if let Some(kept) = kept {
			update.and_where(Expr::col("lease_token").ne(Expr::value(kept)));
		}
		update.returning([Alias::new("model_call_id")]);
		let abandoned: Vec<Option<Uuid>> =
			crate::database::native::query_scalar(&update.to_string(PostgresQueryBuilder))
				.scalar_all(&mut *tx)
				.await?;
		for id in abandoned.into_iter().flatten() {
			crate::apps::execution::repositories::model_calls::finish(
				tx,
				id,
				aidash_domain::model_call::Outcome::Failed,
			)
			.await?;
		}
		Ok(())
	}

	/// Complete a still-dispatched record once. Returns whether it was written.
	/// A complete outcome of a calibration-sample attempt also records its
	/// Deployment-wide sample in the same transaction (ADR 0017).
	pub(crate) async fn complete(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		attempt: Uuid,
		outcome: &UsageOutcome,
	) -> Result<bool> {
		let written = Self::write_completion_for(tx, attempt, Some(run), outcome, false).await?;
		if written && matches!(outcome, UsageOutcome::Completed(_)) {
			Self::record_calibration_sample(tx, attempt).await?;
		}
		// The Budget ledger (#1012): a reported cost, or one call whose cost
		// is unknown. A rejected call cost nothing.
		if written {
			let cost = match outcome {
				UsageOutcome::Completed(usage) => Some(usage.cost.map(|cost| cost.nanocredits)),
				UsageOutcome::Unknown => Some(None),
				UsageOutcome::Rejected { .. } => None,
			};
			if let Some(cost) = cost {
				crate::apps::identity::repositories::budgets::record_spend(
					tx,
					run,
					cost,
					Utc::now(),
				)
				.await?;
			}
		} else if let UsageOutcome::Completed(usage) = outcome {
			use crate::apps::execution::repositories::model_calls;
			let call = Self::model_call(tx, run, attempt).await?;
			let billable = if let Some(call) = call {
				if Self::write_late_completion(tx, attempt, outcome).await? {
					model_calls::settle(tx, call, None, Some(usage)).await?;
					true
				} else {
					false
				}
			} else {
				// Retain the historical behavior of a Run step's abandoned record.
				Self::abandoned(tx, run, attempt).await?
			};
			if billable {
				crate::apps::identity::repositories::budgets::record_spend(
					tx,
					run,
					usage.cost.map(|cost| cost.nanocredits),
					Utc::now(),
				)
				.await?;
			}
		}
		Ok(written)
	}

	pub(crate) async fn write_completion(
		tx: &mut dyn TransactionExecutor,
		attempt: Uuid,
		outcome: &UsageOutcome,
	) -> Result<bool> {
		Self::write_completion_for(tx, attempt, None, outcome, false).await
	}

	pub(crate) async fn record_subnode_spend(
		store: &crate::store::Store,
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		attempt: Uuid,
		outcome: &UsageOutcome,
	) -> Result<()> {
		let UsageOutcome::Completed(usage) = outcome else {
			return Ok(());
		};
		let Some(cost) = usage.cost else {
			return Ok(());
		};
		let Some(row) = crate::database::native::query(
			&Query::select()
				.column("subnode_cost")
				.from(Self::table_name())
				.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("cost_nanocredits").eq(cost.nanocredits))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		else {
			return Ok(());
		};
		let Some(attribution) = row.try_get::<Option<serde_json::Value>>("subnode_cost")? else {
			return Ok(());
		};
		crate::authorization::execution::conductor::journal::record_spend(
			store,
			tx,
			attempt,
			&attribution,
			cost.nanocredits,
		)
		.await
	}

	pub(crate) async fn model_call(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		attempt: Uuid,
	) -> Result<Option<Uuid>> {
		crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("model_call_id"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
				.and_where(Expr::col("model_call_id").is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await
	}

	pub(crate) async fn abandon_auxiliary_attempt(
		tx: &mut dyn TransactionExecutor,
		attempt: Uuid,
	) -> Result<bool> {
		let result = crate::database::native::query(
			&Self::abandon_update()
				.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
				.and_where(Expr::col("model_call_id").is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		Ok(result.rows_affected() == 1)
	}

	pub(crate) async fn write_late_completion(
		tx: &mut dyn TransactionExecutor,
		attempt: Uuid,
		outcome: &UsageOutcome,
	) -> Result<bool> {
		Self::write_completion_for(tx, attempt, None, outcome, true).await
	}

	async fn write_completion_for(
		tx: &mut dyn TransactionExecutor,
		attempt: Uuid,
		run: Option<Uuid>,
		outcome: &UsageOutcome,
		late: bool,
	) -> Result<bool> {
		let mut update = Query::update();
		update
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("outcome"), Expr::value(outcome.as_str()))
			.value_expr(Alias::new("completed_at"), Expr::current_timestamp());
		match outcome {
			UsageOutcome::Completed(usage) => {
				let cost = usage.cost;
				let identity = usage
					.provider_identity
					.as_ref()
					.map(serde_json::to_value)
					.transpose()?;
				update.value_expr(Alias::new("provider_identity"), Expr::value(identity));
				let server_tool_use = if usage.server_tool_use.is_empty() {
					None
				} else {
					Some(serde_json::to_value(&usage.server_tool_use)?)
				};
				update.value_expr(Alias::new("server_tool_use"), Expr::value(server_tool_use));
				for (column, value) in [
					("input_tokens", stored(usage.input_tokens)),
					("output_tokens", stored(usage.output_tokens)),
					("cache_read_tokens", stored(usage.cache_read_tokens)),
					("cache_write_tokens", stored(usage.cache_write_tokens)),
					("reasoning_tokens", stored(usage.reasoning_tokens)),
					("cost_nanocredits", cost.map(|cost| cost.nanocredits)),
					(
						"upstream_cost_nanocredits",
						cost.and_then(|cost| cost.upstream_nanocredits),
					),
				] {
					update.value_expr(Alias::new(column), Expr::value(value));
				}
			}
			UsageOutcome::Rejected { class } => {
				update.value_expr(Alias::new("rejection_class"), Expr::value(class.as_str()));
			}
			UsageOutcome::Unknown => {}
		}
		if let Some(run) = run {
			update.and_where(Expr::col("run_id").eq(Expr::value(run)));
		}
		if late {
			update
				.and_where(Expr::col("late_report_pending").eq(Expr::value(true)))
				.value_expr(Alias::new("late_report_pending"), Expr::value(false));
		}
		let previous = if late {
			UsageOutcome::Unknown.as_str()
		} else {
			DISPATCHED
		};
		let (sql, values) = update
			.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
			.and_where(Expr::col("outcome").eq(Expr::value(previous)))
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}

	/// Whether the attempt was made unknown before its completion arrived.
	async fn abandoned(tx: &mut dyn TransactionExecutor, run: Uuid, attempt: Uuid) -> Result<bool> {
		let outcome: Option<String> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("outcome"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("attempt_id").eq(Expr::value(attempt)))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		Ok(outcome.as_deref() == Some(UsageOutcome::Unknown.as_str()))
	}

	async fn record_calibration_sample(
		tx: &mut dyn TransactionExecutor,
		attempt: Uuid,
	) -> Result<()> {
		let records = Self::objects()
			.filter(Self::field_attempt_id().eq(attempt))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?;
		let Some(record) = records
			.first()
			.filter(|record| record.calibration_sample && record.purpose == "main")
		else {
			return Ok(());
		};
		if let (Some(model), Some(byte_basis), Some(prompt_tokens)) = (
			&record.upstream_model,
			record.byte_basis,
			record.input_tokens,
		) && byte_basis > 0
			&& prompt_tokens > 0
		{
			super::estimate_calibration::EstimateCalibrationSample::record(
				tx,
				model,
				record.projection_version,
				byte_basis,
				prompt_tokens,
			)
			.await?;
		}
		Ok(())
	}
}
