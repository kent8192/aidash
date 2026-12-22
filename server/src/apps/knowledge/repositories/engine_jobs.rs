//! Home-owned bounded engine jobs. Claims, attempts and outcomes survive process cuts.
//! Inputs contain exact evidence identities, never a second copy of memory bodies.
use super::{
	access::Lease, memory_documents::phase2, memory_lookup::Authority, native_memory as repository,
	units,
};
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
mod consolidation;
mod discovery;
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
	Learn {
		run: Uuid,
		revision: i64,
	},
	OffloadedRange {
		run: Uuid,
		from: u64,
		through: u64,
		/// Which `learning::offload_parts` part of the range this job extracts.
		#[serde(default, skip_serializing_if = "is_first_part")]
		part: usize,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		version: Option<OffloadVersion>,
	},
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
	Observation {
		source: Evidence,
		origin_run: Option<Uuid>,
	},
	ClosingRun {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		episode: Option<episodes::Source>,
		duty: DutyPin,
		run: Uuid,
		revision: i64,
		ranges: Vec<aidash_domain::memory::closing::Citation>,
	},
	ManagedObservation {
		source: Evidence,
		duty: DutyPin,
	},
	MentalModel {
		target: Uuid,
		revision: i64,
		sources: Vec<Evidence>,
		origin_run: Option<Uuid>,
	},
}
fn is_first_part(part: &usize) -> bool {
	*part == 0
}
impl Input {
	fn episode(&self) -> Option<&episodes::Source> {
		match self {
			Self::ClosingRun { episode, .. } | Self::VersionedSource { episode, .. } => {
				episode.as_ref()
			}
			_ => None,
		}
	}
	/// Recompute the publishable scope from live sources, including on reentry
	/// after a provider call. Sharing may have changed while the lease was away.
	async fn checked_episode(
		&self,
		lease: &mut Lease<'_>,
		bank: &Bank,
	) -> Result<Option<&episodes::Source>> {
		let (source, run, proof) = match self {
			Self::ClosingRun {
				episode: Some(source),
				run,
				..
			} => (source, Some(*run), None),
			Self::VersionedSource {
				episode: Some(source),
				source: proof,
				..
			} => (source, None, Some(proof)),
			_ => return Ok(None),
		};
		if episodes::describe(lease, bank, run, proof).await? != *source {
			return Err(Error::Forbidden);
		}
		Ok(Some(source))
	}
	fn origin_run(&self) -> Option<Uuid> {
		match self {
			Self::Learn { run, .. } | Self::OffloadedRange { run, .. } => Some(*run),
			Self::VersionedSource { .. }
			| Self::ClosingRun { .. }
			| Self::ManagedObservation { .. } => None,
			Self::Observation { origin_run, .. } | Self::MentalModel { origin_run, .. } => {
				*origin_run
			}
		}
	}
	/// The work part of `application_name` while the job runs (#1823).
	fn work(&self) -> &'static str {
		match self {
			Self::Learn { .. } => "memory:learn",
			Self::OffloadedRange { .. } => "memory:offload_extraction",
			Self::VersionedSource { .. } => "memory:versioned_source",
			Self::ClosingRun { .. } => "memory:closing_extraction",
			Self::Observation { .. } | Self::ManagedObservation { .. } => "memory:observation",
			Self::MentalModel { .. } => "memory:mental_model",
		}
	}
	fn kind(&self) -> &'static str {
		match self {
			Self::Learn { .. }
			| Self::OffloadedRange { .. }
			| Self::VersionedSource { .. }
			| Self::ClosingRun { .. } => "learn",
			Self::Observation { .. } | Self::ManagedObservation { .. } => "observation",
			Self::MentalModel { .. } => "mental_model",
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
	mut input: Input,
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
		if let Input::OffloadedRange { version, .. } = &mut input {
			if matches!(&previous, Input::OffloadedRange { version: None, .. }) {
				// Versions were absent in legacy rows. Keep their operation digest
				// stable so an existing charge/result can be reused on retry.
				*version = None;
			}
			if previous != input {
				return Err(Error::Conflict("offloaded range job changed".into()));
			}
		}
		if matches!(input, Input::VersionedSource { .. }) && previous != input {
			return Err(Error::Conflict("versioned source job changed".into()));
		}
		if matches!(
			input,
			Input::VersionedSource { .. } | Input::ClosingRun { .. }
		) && previous == input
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
		if matches!(input, Input::MentalModel { .. })
			&& previous != input
			&& existing.try_get::<String>("state")? != "complete"
		{
			// Revoke any obsolete claim. A source revision changes the work identity
			// even when the already-stale question's revision stays the same.
			native::query(
				&Query::update()
					.table(Alias::new("memory_engine_jobs"))
					.value(Alias::new("input"), serde_json::to_value(&input)?)
					.value(Alias::new("authority"), lease.saved()?)
					.value(Alias::new("state"), state)
					.value(Alias::new("claim"), None::<Uuid>)
					.value(Alias::new("attempts"), 0_i32)
					.value(Alias::new("next_attempt"), Utc::now())
					.value(Alias::new("last_error"), error)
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

/// Admission/correction schedules only maintenance over already-admitted source units.
/// Derived results may refresh dependent questions, but never propose new Run knowledge.
pub(crate) async fn changed(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	policy: &Policy,
	changed: &[Unit],
	origin_run: Option<Uuid>,
	duty: Option<&DutyPin>,
) -> Result<()> {
	for unit in changed {
		if policy.maintain_observations
			&& !unit.deleted
			&& !unit.stale
			&& !unit.content.kind.derived()
		{
			let id = crate::semantic::native_memory::request_id(
				unit.id,
				&format!("observation:{}", unit.revision),
			)?;
			enqueue(
				lease,
				bank,
				provider,
				policy,
				id,
				if let Some(duty) = duty {
					Input::ManagedObservation {
						source: unit.evidence(),
						duty: DutyPin {
							stage: LearningStage::Consolidation,
							..duty.clone()
						},
					}
				} else {
					Input::Observation {
						source: unit.evidence(),
						origin_run,
					}
				},
				"pending",
				None,
			)
			.await?;
		}
	}
	if duty.is_some() {
		return Ok(());
	}
	consolidation::repairs(lease, bank, provider, policy, changed, origin_run).await?;
	if !policy.refresh_mental_models {
		return Ok(());
	}
	let bank_id = repository::bank_id(lease, bank, false)
		.await?
		.ok_or(Error::Forbidden)?;
	let rows = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("kind").eq("mental_model"))
			.and_where(Expr::col("deleted").eq(false))
			.and_where(Expr::col("stale").eq(true))
			.order_by(Alias::new("id"), Order::Asc)
			.limit(policy.bounds.max_units as u64 + 1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	if rows.len() > policy.bounds.max_units {
		return Err(Error::Conflict(
			"mental model queue exceeds bank capacity".into(),
		));
	}
	for row in rows {
		let model = units::load(lease, row.try_get("id")?, false)
			.await?
			.ok_or(Error::Forbidden)?;
		if model
			.content
			.mental_model
			.as_ref()
			.is_none_or(|m| !m.automatic_refresh)
		{
			continue;
		}
		let mut sources = Vec::new();
		let mut eligible = true;
		for evidence in &model.content.evidence {
			let Evidence::Unit { id, .. } = evidence else {
				eligible = false;
				break;
			};
			let Some(source) = units::load(lease, *id, false).await? else {
				eligible = false;
				break;
			};
			if source.bank != *bank || !source.visible() {
				eligible = false;
				break;
			}
			sources.push(source.evidence());
		}
		if eligible && !sources.is_empty() {
			let id = crate::semantic::native_memory::request_id(
				model.id,
				&format!("mental-model:{}", model.revision),
			)?;
			enqueue(
				lease,
				bank,
				provider,
				policy,
				id,
				Input::MentalModel {
					target: model.id,
					revision: model.revision,
					sources,
					origin_run,
				},
				"pending",
				None,
			)
			.await?;
		}
	}
	Ok(())
}

async fn schedule_learning(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let rows = discovery::page(outside, store).await?;
	for run_id in rows {
		schedule_run(outside, store, run_id).await?;
	}
	Ok(())
}

async fn schedule_run(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run_id: Uuid,
) -> Result<Option<Uuid>> {
	let run: aidash_domain::Run = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.in_scope(&store.run_tenancy(run_id).await?))
	.await?;
	if run.agent_id == aidash_domain::tool::conductor::ID {
		return Ok(None);
	}
	let work = async |lease: &mut Lease<'_>| -> Result<Option<Uuid>> {
		repository::lock_thread(lease, run.thread_id, true).await?;
		let binding = super::bindings::load(lease.tx(), &run.metadata())
			.await?
			.ok_or(Error::Forbidden)?;
		let policy =
			crate::semantic::native_memory::policy(lease, &binding.bank.tenant, &binding.provider)
				.await?;
		let enabled = policy.learn_from_runs;
		enqueue(
			lease,
			&binding.bank,
			&binding.provider,
			&policy,
			run.id,
			Input::Learn {
				run: run.id,
				revision: run.revision,
			},
			if enabled { "pending" } else { "blocked" },
			(!enabled).then_some("learning_disabled_at_completion"),
		)
		.await?;
		if enabled {
			repository::bank_id(lease, &binding.bank, false).await
		} else {
			Ok(None)
		}
	};
	let metadata = run.metadata();
	let scoped = crate::authorization::access::Access::scoped_with_setup(
		outside,
		async || crate::authorization::execution::access_for_run(store, &metadata, true).await,
		async |access| {
			let mut lease = Lease::Inherited(access);
			work(&mut lease).await
		},
	)
	.await;
	let result = match scoped {
		Ok(Some(bank)) => Ok(bank),
		Ok(None) => {
			let scope = store.thread_tenancy(run.thread_id).await?;
			Lease::scoped_within(outside, store, &scope, async |lease| work(lease).await).await
		}
		Err(
			Error::Forbidden
			| Error::ForbiddenBecause(_)
			| Error::CredentialForbidden(_)
			| Error::Conflict(_),
		) => {
			return Ok(None);
		}
		Err(e) => return Err(e),
	};
	match result {
		Ok(bank) => Ok(bank),
		Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => Ok(None),
		Err(e) => Err(e),
	}
}

/// Safe to run from both the janitor and deterministic recovery tests.
pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<usize> {
	use reinhardt::query::{BinOper, Func, types::PgBinOper};
	schedule_learning(outside, store).await?;
	managed::schedule(outside, store).await?;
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
	let ids = rows
		.iter()
		.map(|r| r.try_get::<Uuid>("id"))
		.collect::<Result<Vec<_>>>()?;
	// Each job waits for providers between its own transactions, so each one runs
	// on a capability root of its own (ADR 0234).
	let outcomes = crate::database::provider_io::map_isolated_roots(
		ids,
		aidash_application::memory::dreaming::PARALLELISM,
		|id| {
			let store = store.clone();
			move |outside| Box::pin(async move { process(outside, &store, id).await })
		},
	)
	.await;
	super::memory_documents::phase2::sweep(&store.pool).await?;
	let mut processed = 0;
	for outcome in outcomes {
		if outcome.map_err(|error| Error::Internal(error.to_string()))?? {
			processed += 1;
		}
	}
	Ok(processed)
}

async fn process(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
) -> Result<bool> {
	enum ClaimedJob {
		Skipped,
		Exhausted,
		Run {
			bank: Bank,
			provider: EntityRef,
			claim: Uuid,
			input: Input,
			authority: serde_json::Value,
			attempts: usize,
			limit: usize,
		},
	}
	let claimed = store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |claim_tx| {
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
			.fetch_optional(&mut **claim_tx)
			.await?
			else {
				return Ok(ClaimedJob::Skipped);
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
			.fetch_one(&mut **claim_tx)
			.await?;
			let bank = Bank {
				home: bank_row.try_get("home")?,
				tenant: bank_row.try_get("tenant")?,
				thread: bank_row.try_get("thread_id")?,
				participant: bank_row.try_get("participant_id")?,
			};
			let entry = crate::apps::registry::models::Definition::read_of(
				&mut **claim_tx,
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
				.execute(&mut **claim_tx)
				.await?;
				if let Input::ClosingRun { run, .. } = &input {
					super::closing_prefixes::discard(&mut **claim_tx, *run).await?;
				}
				return Ok(ClaimedJob::Exhausted);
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
			.execute(&mut **claim_tx)
			.await?;
			Ok(ClaimedJob::Run {
				bank,
				provider,
				claim,
				input,
				authority: row.try_get("authority")?,
				attempts,
				limit,
			})
		})
		.await?;
	let ClaimedJob::Run {
		bank,
		provider,
		claim,
		input,
		authority,
		attempts,
		limit,
	} = claimed
	else {
		return Ok(false);
	};
	let outcome = crate::database::labels::work(
		input.work(),
		execute(
			store,
			outside,
			&bank,
			&provider,
			id,
			claim,
			&input,
			authority.clone(),
		),
	)
	.await;
	if !outside.is_usable() {
		// Like a crash, this leaves the attempt counted and the claim to lapse.
		return outcome.map(|()| true);
	}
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
	let mut outage = SettlementOutage::new();
	loop {
		let written = store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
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
				.execute(&mut **tx)
				.await?
				.rows_affected();
				if written == 1
					&& input
						.episode()
						.is_some_and(|source| source.scope() == "personal")
				{
					let saved: crate::apps::knowledge::serializers::service::SavedAuthority =
						serde_json::from_value(authority.clone())?;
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
								.and_where(
									Expr::col("owner").eq(format!("subject:{}", saved.subject)),
								)
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?;
					}
				}
				if written == 1
					&& state != "pending"
					&& let Input::ClosingRun { run, .. } = &input
				{
					super::closing_prefixes::discard(&mut **tx, *run).await?;
				}
				Ok(())
			})
			.await;
		match written {
			Ok(()) => break,
			Err(error) if !outside.is_usable() => return Err(error),
			Err(error) => outage.wait_out(error).await?,
		}
	}
	Ok(outcome.is_ok())
}

/// The waits between settlement writes. A settlement runs again for as long as
/// the database is temporarily unavailable, even past expiry. The claim and
/// `running` state fence the write; a re-claim immediately after recovery can
/// still win the race and spend an attempt. Repeating a committed write changes
/// nothing. It is not a helper that takes the write as a closure, because the
/// future of one that lends the task's `OutsideTx` is not `Send`.
struct SettlementOutage {
	wait: std::time::Duration,
}

impl SettlementOutage {
	fn new() -> Self {
		Self {
			wait: std::time::Duration::from_millis(250),
		}
	}

	/// Wait before the next write, or return an error that no wait can mend.
	async fn wait_out(&mut self, error: Error) -> Result<()> {
		if !error.is_transient_database() {
			return Err(error);
		}
		tracing::warn!(%error, "engine job settlement waits for the database");
		tokio::time::sleep(self.wait).await;
		self.wait = (self.wait * 2).min(std::time::Duration::from_secs(5));
		Ok(())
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
		// Waiting for human review does not consume a model failure attempt.
		Err(Error::Conflict(message)) if message == super::candidates::QUEUE_FULL => {
			("pending", Some("candidate_queue_full"), false)
		}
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
		// Another writer moved the job's sources while it was away from the
		// database. The next attempt reads them again; a change that makes the
		// job ineligible blocks it there. Sources that are still changing on
		// the last attempt block the job, as a change found before any call
		// does, so the discovery that revives blocked jobs can retry it.
		Err(Error::Conflict(message)) if message == CHANGED_DURING_CALL => {
			if last {
				("blocked", Some("authority_or_source_changed"), true)
			} else {
				("pending", Some("sources_changed_during_call"), true)
			}
		}
		Err(
			Error::Forbidden
			| Error::ForbiddenBecause(_)
			| Error::CredentialForbidden(_)
			| Error::Conflict(_),
		) => ("blocked", Some("authority_or_source_changed"), true),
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

/// A conflict found after the job left its first transaction: rows it read
/// there changed while it was away from the database (ADR 0224). The next
/// attempt reads them again and replays any recorded model answer.
pub(crate) const CHANGED_DURING_CALL: &str = "memory_sources_changed_during_call";

/// The outcome of an error met once `job` had reopened the database after a
/// provider call. Waiting for review, for the pinned route or for the Duty's
/// authority keeps its own.
fn changed_during_call(job: Uuid, error: Error) -> Error {
	match error {
		Error::Conflict(message)
			if message != super::candidates::QUEUE_FULL
				&& message != "dreaming_route_unavailable"
				&& message != DUTY_AUTHORITY_UNAVAILABLE =>
		{
			tracing::info!(%job, %message, "memory job sources changed while it was away from the database");
			Error::Conflict(CHANGED_DURING_CALL.into())
		}
		error => error,
	}
}

/// A claimed job's way into the database around its provider calls
/// (ADR 0224). The read transaction takes the Thread's shared lock first
/// (preserving the `threads` -> `memory_banks` lock order of every memory
/// writer) and checks the claim and the job's authority without the Thread's
/// write lock. Each write transaction takes that write lock first, then the
/// claim, then inherits the job's authority again, so nothing the job
/// publishes rests on a lock it held across a call.
struct Claimed<'a> {
	store: &'a Store,
	bank: &'a Bank,
	provider: &'a EntityRef,
	id: Uuid,
	claim: Uuid,
	authority: &'a serde_json::Value,
	/// The Run whose authority the job carries.
	run: Option<Uuid>,
	/// The Duty that pays for and authorizes a managed job.
	duty: Option<&'a DutyPin>,
	episode: Option<&'a episodes::Source>,
}

impl Claimed<'_> {
	async fn with_read<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Lease::scoped_restore(
			outside,
			self.store,
			self.authority.clone(),
			self.bank.thread,
			async |lease| {
				// Lock the Thread for share before reading bank rows or Units so a
				// concurrent memory writer (`threads` -> `memory_banks`) cannot
				// deadlock with `units::load` (`memory_banks`) followed by
				// `repository::list` (`threads`) (#1932).
				repository::lock_thread(lease, self.bank.thread, false).await?;
				self.require_claim(lease, false).await?;
				crate::semantic::native_memory::bank_provider(lease, self.bank, self.provider)
					.await?;
				work(lease).await
			},
		)
		.await
	}

	async fn with_write<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Lease::scoped_restore(
			outside,
			self.store,
			self.authority.clone(),
			self.bank.thread,
			async |lease| {
				repository::lock_thread(lease, self.bank.thread, true).await?;
				// Hold the exact claim through admission, so an expired worker cannot publish.
				self.require_claim(lease, true).await?;
				crate::semantic::native_memory::bank_provider(lease, self.bank, self.provider)
					.await?;
				self.inherit(lease).await?;
				work(lease).await
			},
		)
		.await
	}

	async fn require_claim(&self, lease: &mut Lease<'_>, lock: bool) -> Result<()> {
		let mut select = Query::select();
		select
			.column(Alias::new("id"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("id").eq(Expr::value(self.id)))
			.and_where(Expr::col("claim").eq(Expr::value(self.claim)))
			.and_where(Expr::col("state").eq("running"));
		if lock {
			select.lock(LockType::Update);
		}
		native::query(&select.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **lease.tx())
			.await?
			.map(|_| ())
			.ok_or_else(|| Error::Conflict("engine claim was replaced".into()))
	}

	/// The default Personal route can be pinned even without an explicit Duty.
	/// A completed call may have spent the remaining budget before publication.
	async fn authorize_duty(
		&self,
		lease: &mut Lease<'_>,
		duty: &DutyPin,
		admit: bool,
	) -> Result<memory_learning::AuthorizedDuty> {
		let access = lease.access().ok_or(Error::Forbidden)?;
		let node = access.thread_node(self.bank.thread).await?;
		let authorized = if let Some(source) = self.episode {
			memory_learning::dreaming::authorize(self.store, access, &node, duty, source.scope())
				.await
		} else if admit {
			memory_learning::authorize_duty(self.store, access, &node, duty).await
		} else {
			memory_learning::duty_authority(self.store, access, &node, duty).await
		};
		match authorized {
			Err(
				Error::Forbidden
				| Error::ForbiddenBecause(_)
				| Error::CredentialForbidden(_)
				| Error::Plan(_),
			) => Err(Error::Conflict(DUTY_AUTHORITY_UNAVAILABLE.into())),
			result => result,
		}
	}

	/// The authority the read transaction inherited, inherited again.
	async fn inherit(&self, lease: &mut Lease<'_>) -> Result<()> {
		if let Some(run) = self.run {
			let record: aidash_domain::Run = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **lease.tx())
			.await?;
			if let Some(access) = lease.access() {
				crate::authorization::execution::inherit_run_authority(access, &record).await?;
			}
		}
		if let Some(duty) = self.duty {
			self.authorize_duty(lease, duty, false).await?;
		}
		Ok(())
	}
}

impl super::memory_scope::PhaseLease for Claimed<'_> {
	fn with_lease<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		writes: bool,
		work: Box<
			dyn for<'l, 'a> FnOnce(
					&'l mut Lease<'a>,
					aidash_application::outside_tx::Within<'a, 'o>,
				) -> futures_util::future::BoxFuture<'l, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Lease::scoped_restore_boxed(
			outside,
			self.store,
			self.authority.clone(),
			self.bank.thread,
			false,
			move |lease, within| {
				Box::pin(async move {
					repository::lock_thread(lease, self.bank.thread, writes).await?;
					self.require_claim(lease, writes).await?;
					crate::semantic::native_memory::bank_provider(lease, self.bank, self.provider)
						.await?;
					if writes {
						self.inherit(lease).await?;
					}
					work(lease, within).await
				})
			},
		)
	}
}

/// What the Observation of `sources` needs now: nothing when a job already
/// consolidated this exact source group, otherwise the change that writes
/// `content` at `target`.
///
/// The job built `sources` from a bank snapshot read before its model
/// calls (ADR 0224). If another job has since published an Observation
/// over some of them, the group is no longer complete: writing it would
/// narrow or duplicate that Observation and drop support it keeps. The
/// job then reads the bank again on its next attempt.
async fn observation_change(
	lease: &mut Lease<'_>,
	bank: &Bank,
	bounds: &Bounds,
	target: Uuid,
	sources: &[Unit],
	content: Content,
) -> Result<Option<Change>> {
	let group: std::collections::BTreeSet<_> = sources.iter().map(Unit::evidence).collect();
	let snapshot = repository::list(lease, bank, bounds.max_units, bounds.max_graph_visits).await?;
	let complete =
		aidash_domain::memory::consolidation::preserve_observations(sources, &snapshot, bounds)?;
	if complete
		.iter()
		.map(Unit::evidence)
		.collect::<std::collections::BTreeSet<_>>()
		!= group
	{
		return Err(Error::Conflict("observation group changed".into()));
	}
	let existing = units::load(lease, target, false).await?;
	if existing.as_ref().is_some_and(|unit| {
		unit.visible()
			&& unit.content.kind == Kind::Observation
			&& unit
				.content
				.evidence
				.iter()
				.cloned()
				.collect::<std::collections::BTreeSet<_>>()
				== group
	}) {
		return Ok(None);
	}
	Ok(Some(match existing {
		Some(unit) if !unit.deleted && unit.content.kind == Kind::Observation => Change::Correct {
			id: target,
			expected_revision: unit.revision,
			content,
		},
		None => Change::Add {
			id: target,
			content,
		},
		_ => return Err(Error::Conflict("observation was deleted".into())),
	}))
}

/// Topic hints that the subjects of this job may still read. The models remember
/// what the hints rest on, for [`require_hints`] and for a later attempt.
async fn topic_hints(
	lease: &mut Lease<'_>,
	models: &crate::semantic::services::memory_models::Models,
	tenant: &str,
	target: &aidash_domain::memory::documents::MemoryScope,
) -> Result<Vec<aidash_domain::memory::dreaming::TopicHint>> {
	let subjects = lease.access().ok_or(Error::Forbidden)?.subjects.clone();
	let hints = phase2::scope_topic_hints(lease.tx(), tenant, target, &subjects).await?;
	models.offer_hints(phase2::Audience::new(target, &subjects), hints.sources);
	Ok(hints.topics)
}

/// Refuse to write anything from an answer that saw a topic hint whose source was
/// withdrawn in the meantime. A withdrawal that comes later waits for the caller's
/// transaction. The next attempt asks the model again, without that hint.
async fn require_hints(
	lease: &mut Lease<'_>,
	models: &crate::semantic::services::memory_models::Models,
) -> Result<()> {
	let Some((audience, seen)) = models.hints_seen() else {
		return Ok(());
	};
	let seen: Vec<_> = seen.into_iter().collect();
	let authority = Authority::load(lease.tx(), &models.bank.tenant, &seen, true).await?;
	if audience.may_read(&authority, &seen) {
		Ok(())
	} else {
		Err(Error::Conflict(CHANGED_DURING_CALL.into()))
	}
}

#[allow(clippy::too_many_arguments)]
async fn execute(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	bank: &Bank,
	provider: &EntityRef,
	id: Uuid,
	claim: Uuid,
	input: &Input,
	authority: serde_json::Value,
) -> Result<()> {
	// Run learning and maintenance triggered by Run writes retain the origin's
	// authority and model allowance in addition to the finite bank policy.
	let duty = match input {
		Input::VersionedSource { duty, .. } | Input::ClosingRun { duty, .. }
			if duty.stage == LearningStage::Extraction =>
		{
			Some(duty)
		}
		Input::ManagedObservation { duty, .. } if duty.stage == LearningStage::Consolidation => {
			Some(duty)
		}
		Input::VersionedSource { .. }
		| Input::ClosingRun { .. }
		| Input::ManagedObservation { .. } => {
			return Err(Error::Forbidden);
		}
		_ => None,
	};
	let claimed = Claimed {
		store,
		bank,
		provider,
		id,
		claim,
		authority: &authority,
		run: input.origin_run(),
		duty,
		episode: input.episode(),
	};
	let mut prepared = None;
	if let Input::VersionedSource {
		source: Evidence::DriveFile { file },
		duty,
		..
	} = input
	{
		let (tenant, drive_file) = claimed
			.with_read(outside, async |lease| {
				claimed.authorize_duty(lease, duty, true).await?;
				super::learning::prepare_drive_file(lease, bank.thread, file).await
			})
			.await?;
		prepared = Some(
			super::learning::drive_text_outside(
				store,
				outside,
				&tenant,
				&drive_file,
				file,
				MAX_VERSIONED_SOURCE_BYTES,
			)
			.await?,
		);
	}
	let Some((policy, operation, models)) = claimed
		.with_read(outside, async |lease| {
			let mut policy =
				crate::semantic::native_memory::policy(lease, &bank.tenant, provider).await?;
			let digest =
				aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(input)?);
			let operation = crate::semantic::native_memory::request_id(
				id,
				&if matches!(input, Input::MentalModel { .. }) {
					format!("engine-operation:{digest}")
				} else {
					"engine-operation".into()
				},
			)?;
			let run_id = input.origin_run();
			if let Some(run) = run_id {
				let record: aidash_domain::Run = crate::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("id").eq(Expr::value(run)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(&mut **lease.tx())
				.await?;
				if let Some(access) = lease.access() {
					crate::authorization::execution::inherit_run_authority(access, &record).await?;
				}
			}
			if matches!(input, Input::ManagedObservation { .. }) {
				// The selected chat route is approved for fact consolidation.
				// Keyword neighbors remain available without a second paid route.
				policy.embedding = None;
			}
			// Another job has already published this source at this scope.
			if let Some(source) = input.checked_episode(lease, bank).await?
				&& source.open(lease).await?.is_none()
			{
				return Ok(None);
			}
			let models = if let Some(duty) = duty {
				let duty = claimed.authorize_duty(lease, duty, true).await?;
				crate::semantic::services::memory_models::Models::resolve_managed(
					store,
					lease,
					provider.clone(),
					bank.clone(),
					policy.clone(),
					operation,
					digest,
					duty,
				)
				.await?
			} else if run_id.is_some() {
				crate::semantic::services::memory_models::Models::resolve(
					store,
					lease,
					provider.clone(),
					bank.clone(),
					policy.clone(),
					operation,
					digest,
					run_id,
				)
				.await?
			} else {
				crate::semantic::services::memory_models::Models::resolve_index(
					store,
					lease,
					provider.clone(),
					bank.clone(),
					policy.clone(),
					operation,
					digest,
				)
				.await?
			};
			Ok(Some((policy, operation, models)))
		})
		.await?
	else {
		return Ok(());
	};
	let mut models = models.resolve_origins(outside).await?;
	if matches!(
		input,
		Input::Observation { .. } | Input::ManagedObservation { .. }
	) {
		models.allow_refreshed_observation_sources();
	}
	let engine = aidash_application::memory::Engine {
		provider,
		policy: &policy,
		models: &models,
	};
	let mut delivered = Vec::new();
	let mut phases = super::memory_scope::NativePhases {
		store,
		models: &models,
		open: &claimed,
		delivered: &mut delivered,
		start_keyword_scores: None,
		reopened: false,
	};
	let learned = async {
		// Extracted facts the host could not admit.
		let mut dropped = 0_usize;
		match input {
			Input::OffloadedRange {
				run,
				from,
				through,
				part,
				version,
			} => {
				if provider.id != aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
					|| provider.version
						!= aidash_domain::registry::bindings::memory_defaults::VERSION
					|| !policy.learn_from_runs
				{
					return Err(Error::Forbidden);
				}
				let proof = Evidence::JournalRange {
					run_id: *run,
					from_seq: *from,
					through_seq: *through,
				};
				let text = claimed
					.with_read(outside, async |lease| {
						let record: aidash_domain::Run = crate::database::query_as(
							&Query::select()
								.column(ColumnRef::Asterisk)
								.from(Alias::new("task_executions"))
								.and_where(Expr::col("id").eq(Expr::value(*run)))
								.to_string(PostgresQueryBuilder),
						)
						.fetch_one(&mut **lease.tx())
						.await?;
						if offloads::eligible(lease, &record, *from, *through).await?
							!= [*from..=*through]
						{
							return Err(Error::Forbidden);
						}
						let text =
							super::learning::offloaded_range(lease, bank, &proof, &policy.bounds)
								.await?;
						let parts = match version {
							Some(version) => version.parts(&text)?,
							None => {
								super::learning::offload_parts(&text, policy.bounds.max_input_bytes)
							}
						};
						parts
							.get(*part)
							.map(|value| (*value).to_owned())
							.ok_or_else(|| Error::Conflict("offloaded range part changed".into()))
					})
					.await?;
				dropped = engine
					.learn(
						outside,
						&mut phases,
						bank,
						&proof,
						&text,
						std::slice::from_ref(&proof),
					)
					.await?
					.dropped;
			}
			Input::Learn { run, revision } => {
				if !policy.learn_from_runs {
					return Err(Error::Forbidden);
				}
				let proof = claimed
					.with_read(outside, async |lease| {
						let record: aidash_domain::Run = crate::database::query_as(
							&Query::select()
								.column(ColumnRef::Asterisk)
								.from(Alias::new("task_executions"))
								.and_where(Expr::col("id").eq(Expr::value(*run)))
								.lock(LockType::Share)
								.to_string(PostgresQueryBuilder),
						)
						.fetch_one(&mut **lease.tx())
						.await?;
						if !record.is_local(store.deployment.as_str())
							|| record.thread_id != bank.thread
							|| record.revision != *revision
							|| !matches!(
								record.state,
								aidash_domain::run_state::RunState::Completed(_)
							) || !super::units::clean_evidence(&record.causes)
						{
							return Err(Error::Conflict("Run is not eligible for learning".into()));
						}
						let proof = Evidence::Run {
							id: *run,
							revision: *revision,
							digest: super::units::run_proof_digest(&record)?,
						};
						let (text, evidence) =
							super::learning::input(lease, bank, &proof, &policy.bounds).await?;
						Ok((proof, text, evidence))
					})
					.await?;
				dropped = engine
					.learn(outside, &mut phases, bank, &proof.0, &proof.1, &proof.2)
					.await?
					.dropped;
			}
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
				let hints = claimed
					.with_read(outside, async |lease| {
						let Some(source) = input.checked_episode(lease, bank).await? else {
							return Ok(Vec::new());
						};
						topic_hints(lease, &models, &bank.tenant, &source.origin.scope).await
					})
					.await?;
				let result = closing::learn(
					outside, &claimed, &models, bank, duty, *run, *revision, ranges, &hints,
				)
				.await?;
				dropped = usize::from(result.incomplete);
				phases.reopened = true;
				claimed
					.with_write(outside, async |lease| {
						if let Some(source) = input.checked_episode(lease, bank).await? {
							source
								.publish(lease, &models, result, (0, 1), &Default::default())
								.await?;
						}
						super::closing_prefixes::discard(&mut **lease.tx(), *run).await
					})
					.await?;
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
				let text = claimed
					.with_read(outside, async |lease| {
						super::learning::versioned_text(
							prepared,
							lease,
							bank,
							source,
							MAX_VERSIONED_SOURCE_BYTES,
						)
						.await
					})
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
				let hints = claimed
					.with_read(outside, async |lease| {
						let Some(episode) = input.checked_episode(lease, bank).await? else {
							return Ok(Vec::new());
						};
						topic_hints(lease, &models, &bank.tenant, &episode.origin.scope).await
					})
					.await?;
				match (text, partition) {
					(Some(text), Some(partition)) => {
						let parts = partition.parts(text)?;
						let text = parts.get(*part).ok_or_else(|| {
							Error::Conflict("versioned memory source part changed".into())
						})?;
						let learned = engine
							.learn_versioned_source_with_hints(
								outside,
								&mut phases,
								bank,
								source,
								text,
								&hints,
							)
							.await?;
						dropped = learned.dropped;
						result.merge(learned.facts, dropped > 0);
						result.merge_meta(learned.topic_slug, learned.title, learned.summary);
					}
					(None, None) if *part == 0 => {}
					_ => return Err(Error::Conflict("versioned memory source changed".into())),
				}
				phases.reopened = true;
				claimed
					.with_write(outside, async |lease| {
						let authorized = if let Some(episode) =
							input.checked_episode(lease, bank).await?
						{
							units::current(
								lease,
								bank.thread,
								std::slice::from_ref(source),
								policy.bounds.max_graph_visits,
							)
							.await?;
							episode
								.publish(
									lease,
									&models,
									result,
									(
										*part,
										partition.as_ref().map_or(1, OffloadVersion::part_count),
									),
									&rationale,
								)
								.await?
						} else {
							std::collections::BTreeMap::from([(*part, result.facts)])
						};
						for (part, facts) in authorized {
							super::memory_scope::store_source_facts(
								lease, &models, source, part, &facts,
							)
							.await?;
						}
						Ok(())
					})
					.await?;
			}
			Input::Observation { source, .. } | Input::ManagedObservation { source, .. } => {
				if !policy.maintain_observations {
					return Err(Error::Forbidden);
				}
				let Evidence::Unit {
					id: source_id,
					revision,
					..
				} = source
				else {
					return Err(Error::Invalid("observation source".into()));
				};
				let (source_unit, snapshot) = claimed
					.with_read(outside, async |lease| {
						let source_unit = units::load(lease, *source_id, false)
							.await?
							.ok_or(Error::Forbidden)?;
						if source_unit.bank != *bank
							|| source_unit.revision != *revision
							|| !source_unit.visible()
							|| source_unit.content.kind.derived()
						{
							return Err(Error::Conflict("observation source changed".into()));
						}
						let snapshot = repository::list(
							lease,
							bank,
							policy.bounds.max_units,
							policy.bounds.max_graph_visits,
						)
						.await?;
						Ok((source_unit, snapshot))
					})
					.await?;
				let consolidated = engine
					.consolidate(outside, &mut phases, &source_unit, &snapshot)
					.await?;
				let sources = &consolidated.units;
				let target =
					crate::semantic::native_memory::request_id(sources[0].id, "observation-unit")?;
				let mut placeholder = source_unit.content.clone();
				placeholder.kind = Kind::Observation;
				placeholder.verification = Verification::Unverified;
				placeholder.evidence = sources.iter().map(Unit::evidence).collect();
				placeholder.links.clear();
				// Another bounded job already consolidated this exact source
				// group. A crash/replay or duplicate trigger cannot synthesize
				// it again, and a deleted Observation is not paid for.
				let already_done = claimed
					.with_write(outside, async |lease| {
						if observation_change(
							lease,
							bank,
							&policy.bounds,
							target,
							sources,
							placeholder,
						)
						.await?
						.is_none()
						{
							consolidation::retire(
								lease, bank, provider, &policy, id, target, sources,
							)
							.await?;
							Ok(true)
						} else {
							Ok(false)
						}
					})
					.await?;
				phases.reopened = true;
				if already_done {
					return Ok(dropped);
				}
				let content = engine
					.derive_observation(outside, &mut phases, bank, &consolidated)
					.await?;
				// Decide again: another job may have written this Observation
				// while this one waited for the model.
				claimed
					.with_write(outside, async |lease| {
						if let Some(change) = observation_change(
							lease,
							bank,
							&policy.bounds,
							target,
							sources,
							content,
						)
						.await?
						{
							repository::mutate_origin(
								lease,
								&Mutation {
									operation_id: operation,
									provider: provider.clone(),
									bank: bank.clone(),
									changes: vec![change],
								},
								&policy.bounds,
								models.run,
							)
							.await?;
						}
						consolidation::retire(lease, bank, provider, &policy, id, target, sources)
							.await
					})
					.await?;
			}
			Input::MentalModel {
				target,
				revision,
				sources,
				..
			} => {
				if !policy.refresh_mental_models {
					return Err(Error::Forbidden);
				}
				let (target_unit, current) = claimed
					.with_read(outside, async |lease| {
						let target_unit = units::load(lease, *target, false)
							.await?
							.ok_or(Error::Forbidden)?;
						if target_unit.bank != *bank
							|| target_unit.revision != *revision
							|| target_unit.deleted
							|| target_unit
								.content
								.mental_model
								.as_ref()
								.is_none_or(|m| !m.automatic_refresh)
						{
							return Err(Error::Conflict("recurring question changed".into()));
						}
						let mut current = Vec::new();
						for source in sources {
							let Evidence::Unit { id, revision, .. } = source else {
								return Err(Error::Invalid("recurring question source".into()));
							};
							let unit = units::load(lease, *id, false)
								.await?
								.ok_or(Error::Forbidden)?;
							if unit.bank != *bank || unit.revision != *revision {
								return Err(Error::Conflict("question source changed".into()));
							}
							current.push(unit);
						}
						Ok((target_unit, current))
					})
					.await?;
				engine
					.maintain(
						outside,
						&mut phases,
						&Mutation {
							operation_id: operation,
							provider: provider.clone(),
							bank: bank.clone(),
							changes: vec![Change::Correct {
								id: *target,
								expected_revision: *revision,
								content: target_unit.content,
							}],
						},
						Kind::MentalModel,
						&current,
					)
					.await?;
			}
		}
		Ok(dropped)
	}
	.await;
	let dropped = match learned {
		Ok(dropped) => dropped,
		Err(error) if phases.reopened => return Err(changed_during_call(id, error)),
		Err(error) => return Err(error),
	};
	// Claim outcome and publication commit together; a crash after commit is idempotent.
	claimed
		.with_write(outside, async |lease| {
			let rows = native::query(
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
					.and_where(Expr::col("state").eq("running"))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
			.rows_affected();
			if rows != 1 {
				return Err(Error::Conflict("engine claim was replaced".into()));
			}
			Ok(())
		})
		.await
}
