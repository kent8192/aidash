//! Home-owned bounded engine jobs for Dreaming Phase 1. Claims, attempts and outcomes survive process cuts.
//! Inputs contain exact evidence identities, never a second copy of memory bodies.
use super::{access::Lease, native_memory as repository};
use crate::{
	Error, Result,
	apps::knowledge::services::memory_learning::{self, DutyPin, LearningStage},
	database::native,
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{memory::*, registry::EntityRef};
use chrono::{Duration, Utc};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, LockBehavior, LockType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
pub(crate) mod closing;
mod completion;
mod episodes;
mod managed;
pub(crate) mod offloads;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
#[cfg(test)]
mod tests;
pub(crate) use completion::completion_ready;
const MAX_VERSIONED_SOURCE_BYTES: usize = 1024 * 1024;
const DUTY_AUTHORITY_UNAVAILABLE: &str = "memory_duty_authority_unavailable";
use offloads::OffloadVersion;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
	VersionedSource {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		episode: Option<episodes::Source>,
		duty: DutyPin,
		source: Evidence,
		source_key: String,
		part: usize,
		partition: Option<OffloadVersion>,
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		priority: bool,
	},
	ClosingRun {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		episode: Option<episodes::Source>,
		duty: DutyPin,
		run: Uuid,
		revision: i64,
		ranges: Vec<aidash_domain::memory::closing::Citation>,
	},
}
impl Input {
	fn episode(&self) -> Option<&episodes::Source> {
		match self {
			Self::ClosingRun { episode, .. } | Self::VersionedSource { episode, .. } => {
				episode.as_ref()
			}
		}
	}
	fn kind(&self) -> &'static str {
		match self {
			Self::VersionedSource { .. } | Self::ClosingRun { .. } => "learn",
		}
	}
}

#[allow(clippy::too_many_arguments)] // Persist independent scope, policy, receipt, input and outcome fields.
async fn enqueue(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	policy: &Policy,
	id: Uuid,
	input: Input,
	state: &str,
	error: Option<&str>,
) -> Result<()> {
	let bank_id = repository::bank_id(lease, bank, false)
		.await?
		.ok_or(Error::Forbidden)?;
	if let Some(existing) = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	{
		if existing.try_get::<Uuid>("bank_id")? != bank_id
			|| existing.try_get::<String>("provider_id")? != provider.id
			|| existing.try_get::<String>("provider_version")? != provider.version
		{
			return Err(Error::Conflict("engine job scope changed".into()));
		}
		let previous: Input = serde_json::from_value(existing.try_get("input")?)?;
		if matches!(input, Input::VersionedSource { .. }) && previous != input {
			return Err(Error::Conflict("versioned source job changed".into()));
		}
		if previous == input
			&& state == "pending"
			&& existing.try_get::<String>("state")? == "blocked"
		{
			// Discovery has verified the same enrollment and source again.
			// Keep the job and model-operation IDs so completed calls replay.
			native::query(
				&Query::update()
					.table(Alias::new("memory_engine_jobs"))
					.value(Alias::new("state"), state)
					.value(Alias::new("claim"), None::<Uuid>)
					.value(Alias::new("attempts"), 0_i32)
					.value(Alias::new("next_attempt"), Utc::now())
					.value(Alias::new("last_error"), None::<String>)
					.value(Alias::new("last_error_detail"), None::<String>)
					.value(Alias::new("updated_at"), Utc::now())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
		}
		return Ok(());
	}
	repository::record_capacity(
		lease,
		bank_id,
		"memory_engine_jobs",
		policy.retention.max_model_operations,
	)
	.await?;
	let now = Utc::now();
	let authority = lease.saved()?;
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_engine_jobs"))
			.columns(
				[
					"id",
					"bank_id",
					"provider_id",
					"provider_version",
					"kind",
					"input",
					"authority",
					"state",
					"attempts",
					"claim",
					"next_attempt",
					"last_error",
					"created_at",
					"updated_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.expr(Expr::value(bank_id))
					.expr(Expr::value(&provider.id))
					.expr(Expr::value(&provider.version))
					.expr(Expr::value(input.kind()))
					.expr(Expr::value(serde_json::to_value(input)?))
					.expr(Expr::value(authority))
					.expr(Expr::value(state))
					.expr(Expr::value(0_i32))
					.expr(Expr::value(None::<Uuid>))
					.expr(Expr::value(now))
					.expr(Expr::value(error))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(crate::database::scope::tenant_of(
						"memory_banks",
						"id",
						bank_id,
					))
					.to_owned(),
			)
			.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	Ok(())
}

/// Safe to run from both the janitor and deterministic recovery tests.
pub(crate) async fn sweep(store: &Store) -> Result<usize> {
	use reinhardt::query::{BinOper, Func, types::PgBinOper};
	managed::schedule(store).await?;
	super::closing_prefixes::prune(store).await?;
	let rows = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("state").is_in(["pending", "running"]))
			.and_where(Expr::col("next_attempt").lte(Expr::value(Utc::now())))
			.order_by_expr(
				Func::coalesce(vec![
					Expr::col("input")
						.binary(
							BinOper::PgOperator(PgBinOper::JsonGetAsText),
							Expr::value("priority"),
						)
						.eq("true"),
					Expr::value(false).into(),
				]),
				Order::Desc,
			)
			.order_by(Alias::new("next_attempt"), Order::Asc)
			.limit(32)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.in_scope(&MAINTENANCE))
	.await?;
	use futures_util::{StreamExt, stream};
	let ids = rows
		.iter()
		.map(|r| r.try_get::<Uuid>("id"))
		.collect::<Result<Vec<_>>>()?;
	let outcomes = stream::iter(ids)
		.map(|id| Box::pin(process(store, id)))
		.buffer_unordered(aidash_application::memory::dreaming::PARALLELISM)
		.collect::<Vec<_>>()
		.await;
	super::memory_documents::phase2::sweep(&store.pool).await?;
	Ok(outcomes
		.into_iter()
		.collect::<Result<Vec<_>>>()?
		.into_iter()
		.filter(|v| *v)
		.count())
}

async fn process(store: &Store, id: Uuid) -> Result<bool> {
	let mut claim_tx = store.pool.begin(&MAINTENANCE).await?;
	let Some(row) = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("state").is_in(["pending", "running"]))
			.and_where(Expr::col("next_attempt").lte(Expr::value(Utc::now())))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *claim_tx)
	.await?
	else {
		return Ok(false);
	};
	let input: Input = row.try_get("input")?;
	let provider = EntityRef {
		id: row.try_get("provider_id")?,
		version: row.try_get("provider_version")?,
	};
	let bank_row = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("id").eq(Expr::value(row.try_get::<Uuid>("bank_id")?)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *claim_tx)
	.await?;
	let bank = Bank {
		home: bank_row.try_get("home")?,
		tenant: bank_row.try_get("tenant")?,
		thread: bank_row.try_get("thread_id")?,
		participant: bank_row.try_get("participant_id")?,
	};
	let entry = crate::apps::registry::models::Definition::read_of(
		&mut *claim_tx,
		&bank.tenant,
		&provider.id,
		&provider.version,
	)
	.await?;
	let policy: ProviderConfig = serde_json::from_value(entry.config)?;
	policy.policy.validate()?;
	let limit = policy.policy.bounds.max_retries;
	let attempts = row.try_get::<i32>("attempts")? as usize;
	if attempts >= limit {
		native::query(
			&Query::update()
				.table(Alias::new("memory_engine_jobs"))
				.value(Alias::new("state"), "failed")
				.value(Alias::new("last_error"), "retry_limit_exhausted")
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *claim_tx)
		.await?;
		if let Input::ClosingRun { run, .. } = &input {
			super::closing_prefixes::discard(&mut *claim_tx, *run).await?;
		}
		claim_tx.commit().await?;
		return Ok(false);
	}
	let claim = Uuid::now_v7();
	// Several bounded model calls may be needed; an abandoned claim becomes due again.
	let timeout = i64::try_from(policy.policy.bounds.max_model_calls)
		.unwrap()
		.saturating_mul(i64::from(policy.policy.bounds.max_call_seconds))
		.saturating_add(30);
	native::query(
		&Query::update()
			.table(Alias::new("memory_engine_jobs"))
			.value(Alias::new("state"), "running")
			.value(Alias::new("claim"), claim)
			.value(Alias::new("attempts"), (attempts + 1) as i32)
			.value(
				Alias::new("next_attempt"),
				Utc::now() + Duration::seconds(timeout),
			)
			.value(Alias::new("updated_at"), Utc::now())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *claim_tx)
	.await?;
	claim_tx.commit().await?;
	let outcome = execute(
		store,
		&bank,
		&provider,
		id,
		claim,
		&input,
		row.try_get("authority")?,
	)
	.await;
	let (state, error, consumed) =
		if input.episode().is_some() && matches!(outcome, Err(Error::Plan(_))) {
			("blocked", Some("dreaming_route_unavailable"), false)
		} else {
			settled(&outcome, attempts + 1 >= limit)
		};
	let detail = outcome.as_ref().err().map(error_detail);
	// Only this write restores an attempt the outcome did not use, and a crash leaves
	// the attempt counted. Waiting out a database outage here keeps the claim's
	// attempt from being spent on it (#728).
	settle_while_claimed(|| async {
		let mut tx = store.pool.begin(&MAINTENANCE).await?;
		let written = native::query(
			&Query::update()
				.table(Alias::new("memory_engine_jobs"))
				.value(Alias::new("state"), state)
				.value(Alias::new("last_error"), error)
				.value(Alias::new("last_error_detail"), detail.clone())
				.value(
					Alias::new("attempts"),
					(attempts + usize::from(consumed)) as i32,
				)
				.value(
					Alias::new("next_attempt"),
					Utc::now() + Duration::seconds(30),
				)
				.value(Alias::new("updated_at"), Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("claim").eq(Expr::value(claim)))
				.and_where(Expr::col("state").eq("running"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?
		.rows_affected();
		if written == 1
			&& input
				.episode()
				.is_some_and(|source| source.scope() == "personal")
		{
			let saved: crate::apps::knowledge::serializers::service::SavedAuthority =
				row.try_get("authority")?;
			let reason = match error {
				Some("budget_exhausted") => Some("budget_exhausted"),
				Some("dreaming_route_unavailable") => Some("pinned_route_unavailable"),
				_ => None,
			};
			if let Some(reason) = reason {
				native::query(
					&Query::update()
						.table("memory_dreaming_routes")
						.value("deferral", reason)
						.and_where(Expr::col("tenant").eq(saved.tenant))
						.and_where(Expr::col("owner").eq(format!("subject:{}", saved.subject)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
			}
		}
		if written == 1
			&& state != "pending"
			&& let Input::ClosingRun { run, .. } = &input
		{
			super::closing_prefixes::discard(&mut *tx, *run).await?;
		}
		tx.commit().await
	})
	.await?;
	Ok(outcome.is_ok())
}

/// Run a settlement write again for as long as the database is temporarily
/// unavailable, even past expiry. The claim and `running` state fence the write;
/// a re-claim immediately after recovery can still win the race and spend an attempt.
/// Repeating a committed write changes nothing. Other errors are returned.
async fn settle_while_claimed<Write, Fut>(mut write: Write) -> Result<()>
where
	Write: FnMut() -> Fut,
	Fut: std::future::Future<Output = Result<()>>,
{
	let mut wait = std::time::Duration::from_millis(250);
	loop {
		let error = match write().await {
			Ok(()) => return Ok(()),
			Err(error) => error,
		};
		if !error.is_transient_database() {
			return Err(error);
		}
		tracing::warn!(%error, "engine job settlement waits for the database");
		tokio::time::sleep(wait).await;
		wait = (wait * 2).min(std::time::Duration::from_secs(5));
	}
}

/// The most bytes of an error's text a job keeps in `last_error_detail`.
const ERROR_DETAIL_BYTES: usize = 512;

/// The text of the error that ended an attempt, cut on a character boundary to
/// at most [`ERROR_DETAIL_BYTES`]. `last_error` keeps only a fixed code, which
/// cannot tell, for example, which extraction rule refused a model's answer
/// (#1163).
fn error_detail(error: &Error) -> String {
	let mut text = error.to_string();
	if text.len() > ERROR_DETAIL_BYTES {
		let mut end = ERROR_DETAIL_BYTES;
		while !text.is_char_boundary(end) {
			end -= 1;
		}
		text.truncate(end);
	}
	text
}

/// The job state and error an execution outcome leaves, and whether it used up
/// one of the job's model attempts. `last` is true on the job's final attempt.
fn settled(outcome: &Result<()>, last: bool) -> (&'static str, Option<&'static str>, bool) {
	match outcome {
		Ok(()) => ("complete", None, true),
		// An earlier model attempt is still inside its call deadline. Waiting
		// for it makes no provider call, so it does not consume one either.
		Err(Error::RemoteSemantic(crate::semantic::remote::Failure::Pending)) => {
			("pending", Some("model_call_pending"), false)
		}
		// A Budget at its Hard Limit refused the model call before it was
		// sent (#1012): the job waits for the Budget without using an attempt.
		Err(Error::BudgetExhausted { .. }) => ("pending", Some("budget_exhausted"), false),
		Err(Error::Conflict(message)) if message == "dreaming_route_unavailable" => {
			("blocked", Some("dreaming_route_unavailable"), false)
		}
		Err(Error::Conflict(message)) if message == DUTY_AUTHORITY_UNAVAILABLE => {
			("blocked", Some(DUTY_AUTHORITY_UNAVAILABLE), false)
		}
		Err(Error::Forbidden | Error::CredentialForbidden(_) | Error::Conflict(_)) => {
			("blocked", Some("authority_or_source_changed"), true)
		}
		// A model call whose retry ledger is spent cannot succeed on a later claim.
		Err(
			Error::Invalid(_)
			| Error::RemoteSemantic(
				crate::semantic::remote::Failure::RetriesExhausted
				| crate::semantic::remote::Failure::DurableMemoryBudget,
			),
		) => ("failed", Some("invalid_or_exhausted_work"), true),
		// The embedding model cannot meet the Tenant's Data Protection Level:
		// no retry helps until the model is switched or the level lowered (#963).
		Err(Error::RemoteSemantic(crate::semantic::remote::Failure::DataProtection)) => {
			("failed", Some("data_protection"), true)
		}
		// The database, not the engine, stopped this attempt (#728).
		Err(error) if error.is_transient_database() => {
			("pending", Some("database_unavailable"), false)
		}
		Err(_) => (
			if last { "failed" } else { "pending" },
			Some("engine_unavailable"),
			true,
		),
	}
}

async fn execute(
	store: &Store,
	bank: &Bank,
	provider: &EntityRef,
	id: Uuid,
	claim: Uuid,
	input: &Input,
	authority: serde_json::Value,
) -> Result<()> {
	let mut lease = Lease::restore(store, authority, bank.thread).await?;
	let result = async {
		repository::lock_thread(&mut lease, bank.thread, true).await?;
		// Hold the exact claim through admission, so an expired worker cannot publish.
		let active = native::query(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("memory_engine_jobs"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("claim").eq(Expr::value(claim)))
				.and_where(Expr::col("state").eq("running"))
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **lease.tx())
		.await?;
		if active.is_none() {
			return Err(Error::Conflict("engine claim was replaced".into()));
		}
		crate::semantic::native_memory::bank_provider(&mut lease, bank, provider).await?;
		let policy =
			crate::semantic::native_memory::policy(&mut lease, &bank.tenant, provider).await?;
		let digest =
			aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(input)?);
		let operation = crate::semantic::native_memory::request_id(id, "engine-operation")?;
		let duty = match input {
			Input::VersionedSource { duty, .. } | Input::ClosingRun { duty, .. }
				if duty.stage == LearningStage::Extraction =>
			{
				duty
			}
			Input::VersionedSource { .. } | Input::ClosingRun { .. } => {
				return Err(Error::Forbidden);
			}
		};
		let episode = match input {
			Input::ClosingRun {
				episode: Some(source),
				run,
				..
			} => {
				if episodes::describe(&mut lease, bank, Some(*run), None).await? != *source {
					return Err(Error::Forbidden);
				}
				Some(source)
			}
			Input::VersionedSource {
				episode: Some(source),
				source: proof,
				..
			} => {
				if episodes::describe(&mut lease, bank, None, Some(proof)).await? != *source {
					return Err(Error::Forbidden);
				}
				Some(source)
			}
			_ => None,
		};
		if let Some(source) = episode
			&& source.open(&mut lease).await?.is_none()
		{
			return Ok(());
		}
		let access = lease.access().ok_or(Error::Forbidden)?;
		let node = access.thread_node(bank.thread).await?;
		let authorized = if let Some(source) = episode {
			memory_learning::dreaming::authorize(store, access, &node, duty, source.scope()).await
		} else {
			memory_learning::authorize_duty(store, access, &node, duty).await
		};
		let duty = match authorized {
			Err(Error::Forbidden | Error::CredentialForbidden(_) | Error::Plan(_)) => {
				return Err(Error::Conflict(DUTY_AUTHORITY_UNAVAILABLE.into()));
			}
			result => result?,
		};
		let models = crate::semantic::services::memory_models::Models::resolve_managed(
			store,
			&mut lease,
			provider.clone(),
			bank.clone(),
			policy.clone(),
			operation,
			digest,
			duty,
		)
		.await?;
		let engine = aidash_application::memory::Engine {
			provider,
			policy: &policy,
			models: &models,
		};
		let mut scope = super::memory_scope::Scope {
			store,
			lease: &mut lease,
			models: &models,
		};
		// Extracted facts the host could not admit.
		let dropped;
		match input {
			Input::ClosingRun {
				duty,
				run,
				revision,
				ranges,
				..
			} => {
				if !policy.learn_from_runs {
					return Err(Error::Forbidden);
				}
				let result =
					closing::learn(&mut scope, bank, duty, *run, *revision, ranges).await?;
				dropped = usize::from(result.incomplete);
				if let Some(source) = episode {
					source
						.publish(scope.lease, bank, result, 0, 1, &Default::default())
						.await?;
				}
				super::closing_prefixes::discard(&mut **scope.lease.tx(), *run).await?;
			}
			Input::VersionedSource {
				source,
				part,
				partition,
				..
			} => {
				if let Evidence::ExternalCall {
					scope: external, ..
				} = source && !models.may_learn_external(external)
				{
					return Err(Error::Forbidden);
				}
				let text = super::learning::versioned_text(
					store,
					scope.lease,
					bank,
					source,
					MAX_VERSIONED_SOURCE_BYTES,
				)
				.await?;
				let text = text.as_deref().filter(|text| !text.trim().is_empty());
				let mut result = aidash_domain::memory::dreaming::Episode::default();
				let rationale = if matches!(source, Evidence::HumanResponse { .. }) {
					text.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
						.and_then(|v| serde_json::from_value(v["rationale"].clone()).ok())
						.unwrap_or_default()
				} else {
					Default::default()
				};
				dropped = match (text, partition) {
					(Some(text), Some(partition)) => {
						let parts = partition.parts(text)?;
						let text = parts.get(*part).ok_or_else(|| {
							Error::Conflict("versioned memory source part changed".into())
						})?;
						let learned = engine
							.learn_versioned_source(&mut scope, bank, source, text)
							.await?;
						result.merge(learned.facts, learned.dropped > 0);
						learned.dropped
					}
					(None, None) if *part == 0 => 0,
					_ => return Err(Error::Conflict("versioned memory source changed".into())),
				};
				if let Some(source) = episode {
					source
						.publish(
							scope.lease,
							bank,
							result,
							*part,
							partition.as_ref().map_or(1, OffloadVersion::part_count),
							&rationale,
						)
						.await?;
				}
			}
		}
		// Claim outcome and publication commit together; a crash after commit is idempotent.
		native::query(
			&Query::update()
				.table(Alias::new("memory_engine_jobs"))
				.value(Alias::new("state"), "complete")
				.value(Alias::new("last_error"), None::<String>)
				.value(Alias::new("last_error_detail"), None::<String>)
				.value(
					Alias::new("dropped_facts"),
					i32::try_from(dropped).unwrap_or(i32::MAX),
				)
				.value(Alias::new("updated_at"), Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("claim").eq(Expr::value(claim)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **scope.lease.tx())
		.await?;
		Ok(())
	}
	.await;
	lease.finish(result).await
}
