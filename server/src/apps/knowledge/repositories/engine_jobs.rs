//! Home-owned bounded engine jobs. Claims, attempts and outcomes survive process cuts.
//! Inputs contain exact evidence identities, never a second copy of memory bodies.
use super::{
	access::Lease, memory_documents::phase2, memory_lookup::Authority, native_memory as repository,
	units,
};
use crate::database::leased_settlement::{
	self, SettlementDeadline, SettlementError, SettlementPolicy,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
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
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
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
pub(crate) use managed::{credential, queue_drive_revision};
const MAX_VERSIONED_SOURCE_BYTES: usize = 1024 * 1024;
const DUTY_AUTHORITY_UNAVAILABLE: &str = "memory_duty_authority_unavailable";
pub(super) const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;
use offloads::OffloadVersion;

pub(super) async fn lock_thread_with_deadline(
	lease: &mut Lease<'_>,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
	thread: Uuid,
	exclusive: bool,
) -> Result<()> {
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, lease.tx().as_mut()).await?),
		None => None,
	};
	let held = repository::lock_thread(lease, thread, exclusive).await;
	match guard {
		Some(guard) => guard.settle(lease.tx().as_mut(), held).await,
		None => held,
	}
}

pub(super) async fn lock_job_with_deadline(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
	id: Uuid,
	claim: Option<Uuid>,
	behavior: Option<NonBlocking>,
) -> Result<Option<native::Row>> {
	let mut job_query = Query::select();
	job_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_engine_jobs"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	if let Some(claim) = claim {
		job_query
			.and_where(Expr::col("claim").eq(Expr::value(claim)))
			.and_where(Expr::col("state").eq("running"));
	}
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, &mut *tx).await?),
		None => None,
	};
	let held = lock_order::query_optional(
		&mut *tx,
		LockResource::MemoryEngineJobs,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		behavior,
		job_query,
		None,
	)
	.await;
	match guard {
		Some(guard) => guard.settle(&mut *tx, held).await,
		None => held,
	}
}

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
	/// The rows behind the job's own input, to be taken before its bank. Only
	/// their identities matter here; the job proves each source when it reads it.
	fn sources(&self) -> Vec<Evidence> {
		match self {
			Self::Learn { run, revision } => vec![Evidence::Run {
				id: *run,
				revision: *revision,
				digest: String::new(),
			}],
			Self::OffloadedRange {
				run, from, through, ..
			} => vec![Evidence::JournalRange {
				run_id: *run,
				from_seq: *from,
				through_seq: *through,
			}],
			Self::ClosingRun { run, ranges, .. } => ranges
				.iter()
				.map(|range| Evidence::JournalRange {
					run_id: *run,
					from_seq: range.from_seq,
					through_seq: range.through_seq,
				})
				.collect(),
			Self::VersionedSource { source, .. }
			| Self::Observation { source, .. }
			| Self::ManagedObservation { source, .. } => vec![source.clone()],
			Self::MentalModel { sources, .. } => sources.clone(),
		}
	}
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
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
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
	input: Input,
	state: &str,
	error: Option<&str>,
) -> Result<()> {
	enqueue_with_deadline(lease, bank, provider, policy, id, input, state, error, None).await
}

#[allow(clippy::too_many_arguments)] // Persist independent scope, policy, receipt, input and outcome fields.
async fn enqueue_with_deadline(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	policy: &Policy,
	id: Uuid,
	mut input: Input,
	state: &str,
	error: Option<&str>,
	deadline: Option<&SettlementDeadline>,
) -> Result<()> {
	let bank_id = repository::require_bank_id(lease, bank).await?;
	let mut job_query = Query::select();
	job_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_engine_jobs"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	let guard = match deadline {
		Some(deadline) => Some(
			deadline
				.begin_lock("engine_job_enqueue", lease.tx().as_mut())
				.await?,
		),
		None => None,
	};
	let held = lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryEngineJobs,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		None,
		job_query,
		None,
	)
	.await;
	let existing = match guard {
		Some(guard) => guard.settle(lease.tx().as_mut(), held).await?,
		None => held?,
	};
	if let Some(existing) = existing {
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
	// Collect all pending jobs and enqueue in ascending job ID order so
	// multiple `memory_engine_jobs` row locks never invert.
	let mut pending_jobs = std::collections::BTreeMap::<Uuid, Input>::new();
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
			pending_jobs.insert(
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
			);
		}
	}
	if duty.is_some() {
		for (id, input) in pending_jobs {
			enqueue(lease, bank, provider, policy, id, input, "pending", None).await?;
		}
		return Ok(());
	}
	consolidation::repairs(lease, bank, provider, policy, changed, origin_run).await?;
	if !policy.refresh_mental_models {
		for (id, input) in pending_jobs {
			enqueue(lease, bank, provider, policy, id, input, "pending", None).await?;
		}
		return Ok(());
	}
	let bank_id = repository::require_bank_id(lease, bank).await?;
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
	// Discover all mental-model and source unit IDs unlocked, then load
	// every needed unit in ascending ID order.
	let mut model_ids = Vec::with_capacity(rows.len());
	let mut to_lock = std::collections::BTreeSet::new();
	for row in rows {
		let model_id: Uuid = row.try_get("id")?;
		model_ids.push(model_id);
		to_lock.insert(model_id);
	}
	if !model_ids.is_empty() {
		let evidence_rows = native::query(
			&Query::select()
				.column(Alias::new("evidence"))
				.from(Alias::new("memory_units"))
				.and_where(Expr::col("id").is_in(model_ids.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in evidence_rows {
			if let Ok(evidences) = row.try_get::<Vec<Evidence>>("evidence") {
				for evidence in evidences {
					if let Evidence::Unit { id, .. } = evidence {
						to_lock.insert(id);
					}
				}
			}
		}
	}
	let mut loaded = std::collections::BTreeMap::new();
	for unit_id in to_lock {
		if let Some(unit) = units::load(lease, unit_id, false).await? {
			loaded.insert(unit_id, unit);
		}
	}
	for model_id in model_ids {
		let model = loaded.get(&model_id).ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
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
			let Some(source) = loaded.get(id) else {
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
			pending_jobs.insert(
				id,
				Input::MentalModel {
					target: model.id,
					revision: model.revision,
					sources,
					origin_run,
				},
			);
		}
	}
	for (id, input) in pending_jobs {
		enqueue(lease, bank, provider, policy, id, input, "pending", None).await?;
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
	id: Uuid,
) -> Result<Option<Uuid>> {
	let run: aidash_domain::Run = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.in_scope(&store.run_tenancy(id).await?))
	.await?;
	if run.agent_id == aidash_domain::tool::conductor::ID {
		return Ok(None);
	}
	leased_settlement::settle!("engine_job_schedule_run", SETTLE_POLICY, |deadline| {
		schedule_run_once(outside, store, &run, deadline)
	})
	.map_err(SettlementError::into_error)
}

async fn schedule_run_once(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &aidash_domain::Run,
	deadline: SettlementDeadline,
) -> Result<Option<Uuid>> {
	let work = async |lease: &mut Lease<'_>| -> Result<Option<Uuid>> {
		lock_thread_with_deadline(
			lease,
			Some(&deadline),
			"engine_job_schedule_run",
			run.thread_id,
			true,
		)
		.await?;
		let binding = super::bindings::load(lease.tx(), &run.metadata())
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let policy =
			crate::semantic::native_memory::policy(lease, &binding.bank.tenant, &binding.provider)
				.await?;
		let enabled = policy.learn_from_runs;
		enqueue_with_deadline(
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
			Some(&deadline),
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
		Err(Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::Conflict(_)) => {
			return Ok(None);
		}
		Err(e) => return Err(e),
	};
	match result {
		Ok(bank) => Ok(bank),
		Err(Error::ForbiddenBecause(_) | Error::Conflict(_)) => Ok(None),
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
	let reconciled =
		crate::apps::knowledge::services::memory_reconciliation::sweep(outside, store).await;
	match reconciled {
		Ok(_) => {}
		Err(error) if !outside.is_usable() => return Err(error),
		// What the jobs above achieved does not depend on it.
		Err(error) => tracing::warn!(%error, "memory reconciliation failed"),
	}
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
	let started = tokio::time::Instant::now();
	let Some((input, provider, bank, attempts, limit, claim, authority, timeout)) =
		leased_settlement::settle!("engine_job_claim", SETTLE_POLICY, |deadline| {
			store
				.pool
				.scoped_with(outside, &MAINTENANCE, async |claim_tx| {
					let mut claim_query = Query::select();
					claim_query
						.column(ColumnRef::Asterisk)
						.from(Alias::new("memory_engine_jobs"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.and_where(Expr::col("state").is_in(["pending", "running"]))
						.and_where(Expr::col("next_attempt").lte(Expr::value(Utc::now())));
					let guard = deadline
						.begin_lock("engine_job_claim", claim_tx.as_mut())
						.await?;
					let held = lock_order::query_optional(
						claim_tx.as_mut(),
						LockResource::MemoryEngineJobs,
						vec![LockKey::Uuid(id)],
						LockMode::Update,
						Some(NonBlocking::SkipLocked),
						claim_query,
						None,
					)
					.await;
					let Some(row) = guard.settle(claim_tx.as_mut(), held).await? else {
						return Ok(None);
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
							.and_where(
								Expr::col("id").eq(Expr::value(row.try_get::<Uuid>("bank_id")?)),
							)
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
						return Ok(None);
					}
					let claim = Uuid::now_v7();
					// Several bounded model calls may be needed; an abandoned claim becomes due again.
					let timeout = i64::try_from(policy.policy.bounds.max_model_calls)
						.unwrap()
						.saturating_mul(i64::from(policy.policy.bounds.max_call_seconds))
						.saturating_add(30);
					let authority: serde_json::Value = row.try_get("authority")?;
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
					Ok(Some((
						input, provider, bank, attempts, limit, claim, authority, timeout,
					)))
				})
		})
		.map_err(SettlementError::into_error)?
	else {
		return Ok(false);
	};
	let claimed_until =
		started + std::time::Duration::from_secs(u64::try_from(timeout).unwrap_or_default());
	let personal = input
		.episode()
		.filter(|source| source.scope() == "personal")
		.map(|_| {
			serde_json::from_value::<crate::apps::knowledge::serializers::service::SavedAuthority>(
				authority.clone(),
			)
		})
		.transpose()?;
	let outcome = crate::database::labels::work(
		input.work(),
		execute(
			store, outside, &bank, &provider, id, claim, &input, authority,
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
	let deferred_route = personal
		.zip(error.and_then(deferral))
		.map(|(saved, reason)| (saved.tenant, format!("subject:{}", saved.subject), reason));
	let settlement = std::sync::Arc::new(Settlement {
		id,
		claim,
		state,
		error,
		detail: outcome.as_ref().err().map(error_detail),
		attempts: (attempts + usize::from(consumed)) as i32,
		closing: match &input {
			Input::ClosingRun { run, .. } => Some(*run),
			_ => None,
		},
		deferred_route,
	});
	// Only this write restores an attempt the outcome did not use, and a crash leaves
	// the attempt counted. Outages wait in bounded LeasedSettlement passes while
	// lock contention respects the single deadline (#728, #2016).
	let settled = settle_while_claimed_with_deadline(SETTLE_POLICY, |deadline| {
		settlement.clone().store(store, deadline)
	})
	.await;
	match settled {
		Ok(()) => Ok(outcome.is_ok()),
		// The row is only busy, or the commit reply was lost. The claim fences the same
		// write, so it goes on beside the sweep until the claim lapses instead of leaving
		// the job `running` with an attempt it may never have used (ADR 0233 §2.3).
		Err(error) if is_unsettled(&error) => {
			let store = store.clone();
			let window = claimed_until.saturating_duration_since(tokio::time::Instant::now());
			let slot = store.run_drains.service_slot("engine_job_settlement");
			let _ = crate::database::provider_io::spawn_detached_under(slot, async move {
				let stored = leased_settlement::persist_result(
					"engine_job_settlement",
					SETTLE_POLICY,
					window,
					|deadline| settlement.clone().store(&store, deadline),
				)
				.await;
				if let Err(error) = stored {
					tracing::warn!(job = %settlement.id, %error, "memory job outcome was not stored");
				}
			});
			Ok(false)
		}
		Err(error) => Err(error),
	}
}

/// Whether the outcome of a claimed job may still be missing from its row.
fn is_unsettled(error: &Error) -> bool {
	crate::database::retry::is_transient(error) || error.has_database_code("08007")
}

/// What a finished attempt leaves on its job, written only while the claim stands.
struct Settlement {
	id: Uuid,
	claim: Uuid,
	state: &'static str,
	error: Option<&'static str>,
	detail: Option<String>,
	attempts: i32,
	/// The closing Run whose kept prefix goes once the job is no longer pending.
	closing: Option<Uuid>,
	/// Tenant, owner and reason of the personal route that could not serve the job.
	deferred_route: Option<(String, String, &'static str)>,
}

/// Why a personal episode waits, as its route shows it.
fn deferral(error: &str) -> Option<&'static str> {
	match error {
		"budget_exhausted" => Some("budget_exhausted"),
		"dreaming_route_unavailable" => Some("pinned_route_unavailable"),
		_ => None,
	}
}

impl Settlement {
	/// Store the outcome in one short transaction on a root of its own, so that
	/// the same write can go on beside the sweep after the job's root has ended.
	async fn store(
		self: std::sync::Arc<Self>,
		store: &Store,
		deadline: SettlementDeadline,
	) -> Result<()> {
		let pool = store.pool.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &MAINTENANCE, async |tx| {
					self.write(tx, deadline).await
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Internal(error.to_string()))?
		.value
	}

	async fn write(
		&self,
		tx: &mut native::Transaction,
		deadline: SettlementDeadline,
	) -> Result<()> {
		if lock_job_with_deadline(
			tx.as_mut(),
			Some(&deadline),
			"engine_job_settlement",
			self.id,
			Some(self.claim),
			None,
		)
		.await?
		.is_none()
		{
			return Ok(());
		}
		let written = native::query(
			&Query::update()
				.table(Alias::new("memory_engine_jobs"))
				.value(Alias::new("state"), self.state)
				.value(Alias::new("last_error"), self.error)
				.value(Alias::new("last_error_detail"), self.detail.clone())
				.value(Alias::new("attempts"), self.attempts)
				.value(
					Alias::new("next_attempt"),
					Utc::now() + Duration::seconds(30),
				)
				.value(Alias::new("updated_at"), Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.and_where(Expr::col("claim").eq(Expr::value(self.claim)))
				.and_where(Expr::col("state").eq("running"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if written == 1
			&& let Some((tenant, owner, reason)) = &self.deferred_route
		{
			// The job row is held already, so a busy route is refused and the
			// settlement runs again (ADR 0256 section 1.8).
			lock_order::late::query_optional(
				tx.as_mut(),
				LockResource::MemoryDreamingRoutes,
				vec![LockKey::Text(format!("{tenant}\0{owner}"))],
				LockMode::Update,
				Query::select()
					.column(Alias::new("owner"))
					.from(Alias::new("memory_dreaming_routes"))
					.and_where(Expr::col("tenant").eq(tenant.as_str()))
					.and_where(Expr::col("owner").eq(owner.as_str()))
					.to_owned(),
			)
			.await?;
			native::query(
				&Query::update()
					.table(Alias::new("memory_dreaming_routes"))
					.value(Alias::new("deferral"), *reason)
					.and_where(Expr::col("tenant").eq(tenant.as_str()))
					.and_where(Expr::col("owner").eq(owner.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		if written == 1
			&& self.state != "pending"
			&& let Some(run) = self.closing
		{
			super::closing_prefixes::discard(&mut **tx, run).await?;
		}
		Ok(())
	}
}

fn is_outage_error(error: &Error) -> bool {
	crate::database::retry::is_transient(error)
		&& !error.has_database_code("55P03")
		&& !error.has_database_code("40P01")
		&& !error.has_database_code("40001")
		&& !matches!(error, Error::SweepBusy(_))
}

/// Run a single short bounded settlement pass through `LeasedSettlement`.
/// Lost commit replies (`08007`) and unconfirmed rollbacks halt immediately.
#[cfg_attr(not(test), allow(dead_code))]
async fn settle_claim_once<T, Write, Fut>(
	policy: SettlementPolicy,
	write: Write,
) -> std::result::Result<T, SettlementError>
where
	Write: FnMut(SettlementDeadline) -> Fut,
	Fut: std::future::Future<Output = Result<T>>,
{
	leased_settlement::retry_settlement("engine_job_settlement", policy, write).await
}

/// Run a settlement write through `LeasedSettlement`.
/// - Each pass enforces one absolute wall-clock deadline across retries and locks.
/// - `08007` / unconfirmed rollback halts immediately without retrying.
/// - Lock contention (`55P03` / `40P01` / `40001`) stops once `policy` expires.
/// - Connection/pool outages keep waiting in fresh bounded passes under claim fencing (#728).
async fn settle_while_claimed_with_deadline<Write, Fut>(
	policy: SettlementPolicy,
	mut write: Write,
) -> Result<()>
where
	Write: FnMut(SettlementDeadline) -> Fut,
	Fut: std::future::Future<Output = Result<()>>,
{
	let started = tokio::time::Instant::now();
	let mut reported = started;
	let mut ceiling = std::time::Duration::from_millis(50);
	loop {
		match settle_claim_once(policy, &mut write).await {
			Ok(()) => return Ok(()),
			Err(SettlementError::AmbiguousCommit { error, .. })
			| Err(SettlementError::NonRetryable { error, .. }) => return Err(error),
			Err(SettlementError::RetryExhausted { error, .. }) if is_outage_error(&error) => {
				let now = tokio::time::Instant::now();
				if now.duration_since(reported) >= std::time::Duration::from_secs(60) {
					reported = now;
					tracing::warn!(
						what = "engine_job_settlement",
						waited_seconds = now.duration_since(started).as_secs(),
						%error,
						"still waiting for the database"
					);
				} else {
					tracing::debug!(
						what = "engine_job_settlement",
						%error,
						"waiting for the database"
					);
				}
				let fraction = (Uuid::new_v4().as_u128() % 1_000_001) as f64 / 1_000_000.0;
				tokio::time::sleep(ceiling.mul_f64(fraction)).await;
				ceiling = ceiling
					.saturating_mul(2)
					.min(std::time::Duration::from_secs(2));
			}
			Err(SettlementError::RetryExhausted { error, .. }) => return Err(error),
		}
	}
}

/// Compatibility wrapper for closure callers without explicit lock deadlines.
#[cfg(test)]
async fn settle_while_claimed<Write, Fut>(mut write: Write) -> Result<()>
where
	Write: FnMut() -> Fut,
	Fut: std::future::Future<Output = Result<()>>,
{
	settle_while_claimed_with_deadline(SETTLE_POLICY, |_| write()).await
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
		Err(Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::Conflict(_)) => {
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
/// write lock. Each write transaction takes that write lock and the bank first,
/// then inherits the job's authority again, and locks the claim before it
/// commits, so nothing the job publishes rests on a lock it held across a call.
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
	/// What the job reads beyond the sources of the bank's Units.
	sources: Vec<Evidence>,
	episode: Option<&'a episodes::Source>,
}

impl Claimed<'_> {
	/// The locks and checks every phase opens with. A phase that `writes` claims
	/// the bank for update here, because checking its provider would only share
	/// it and a held lock is never strengthened. It leaves the enrollments and
	/// the job row for [`Self::confirm`], which the Units come before.
	///
	/// One deadline bounds the waits. A phase that cannot open ends the attempt
	/// as a temporary database failure, which costs the job no model attempt.
	async fn enter(&self, lease: &mut Lease<'_>, writes: bool) -> Result<()> {
		let stage = if writes {
			"engine_job_write"
		} else {
			"engine_job_read"
		};
		let deadline = SettlementDeadline::from_policy(SETTLE_POLICY);
		// Lock the Thread before reading bank rows or Units so a concurrent memory
		// writer (`threads` -> `memory_banks`) cannot deadlock with `units::load`
		// (`memory_banks`) followed by `repository::list` (`threads`) (#1932).
		lock_thread_with_deadline(lease, Some(&deadline), stage, self.bank.thread, writes).await?;
		if !writes {
			self.require_claim(lease, false).await?;
			return self.hold_bank(lease, &deadline, stage, false).await;
		}
		self.hold_bank(lease, &deadline, stage, true).await?;
		self.require_claim(lease, false).await?;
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
		Ok(())
	}

	async fn with_phase<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		writes: bool,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Lease::scoped_restore(
			outside,
			self.store,
			self.authority.clone(),
			self.bank.thread,
			async |lease| {
				self.enter(lease, writes).await?;
				work(lease).await
			},
		)
		.await
	}

	async fn with_read<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		self.with_phase(outside, false, work).await
	}

	/// Run `work` in a write phase and confirm the job before it commits.
	async fn with_write<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		self.with_phase(outside, true, async |lease| {
			let value = work(lease).await?;
			self.confirm(lease).await?;
			Ok(value)
		})
		.await
	}

	/// The job's sources, then its bank, in the order every memory writer uses.
	/// A write claims the bank for update here, because checking its provider
	/// would only share it and a held lock is never strengthened.
	async fn hold_bank(
		&self,
		lease: &mut Lease<'_>,
		deadline: &SettlementDeadline,
		stage: &'static str,
		writes: bool,
	) -> Result<()> {
		let guard = deadline.begin_lock(stage, lease.tx().as_mut()).await?;
		let held = repository::hold_bank(lease, self.bank, &self.sources, None, writes).await;
		guard.settle(lease.tx().as_mut(), held).await?;
		crate::semantic::native_memory::bank_provider(lease, self.bank, self.provider).await
	}

	async fn require_claim(&self, lease: &mut Lease<'_>, lock: bool) -> Result<()> {
		self.require_claim_with_deadline(lease, lock, None).await
	}

	async fn require_claim_with_deadline(
		&self,
		lease: &mut Lease<'_>,
		lock: bool,
		deadline: Option<&SettlementDeadline>,
	) -> Result<()> {
		let mut select = Query::select();
		select
			.column(Alias::new("id"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("id").eq(Expr::value(self.id)))
			.and_where(Expr::col("claim").eq(Expr::value(self.claim)))
			.and_where(Expr::col("state").eq("running"));
		let found = if lock {
			let behavior = lock_order::below_high_water(
				lease.tx(),
				LockResource::MemoryEngineJobs,
				Some(&LockKey::Uuid(self.id)),
			)
			.then_some(NonBlocking::Nowait);
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("engine_job_require_claim", lease.tx().as_mut())
						.await?,
				),
				None => None,
			};
			let held = lock_order::query_optional(
				lease.tx().as_mut(),
				LockResource::MemoryEngineJobs,
				vec![LockKey::Uuid(self.id)],
				LockMode::Update,
				behavior,
				select,
				None,
			)
			.await;
			match guard {
				Some(guard) => guard.settle(lease.tx().as_mut(), held).await?,
				None => held?,
			}
		} else {
			native::query(&select.to_string(PostgresQueryBuilder))
				.fetch_optional(&mut **lease.tx())
				.await?
		};
		found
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
		let access = lease.require_access()?;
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
			Err(Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::Plan(_)) => {
				Err(Error::Conflict(DUTY_AUTHORITY_UNAVAILABLE.into()))
			}
			result => result,
		}
	}

	/// What a transaction of this job must still hold when it commits: the
	/// Duty's current authority, and the exact claim, locked until the commit so
	/// an expired worker cannot publish (ADR 0224). A Run's authority is
	/// inherited, and so checked, when each transaction opens.
	async fn confirm(&self, lease: &mut Lease<'_>) -> Result<()> {
		if let Some(duty) = self.duty {
			self.authorize_duty(lease, duty, false).await?;
		}
		let deadline = SettlementDeadline::from_policy(SETTLE_POLICY);
		self.require_claim_with_deadline(lease, true, Some(&deadline))
			.await
	}
}

impl super::memory_scope::PhaseLease for Claimed<'_> {
	/// Work publishes facts between model calls, so every write phase is
	/// confirmed like the last one.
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
					self.enter(lease, writes).await?;
					work(lease, within).await?;
					if writes {
						self.confirm(lease).await?;
					}
					Ok(())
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
	let subjects = lease.require_access()?.subjects.clone();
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
			return Err(Error::Internal(
				"engine job stage does not match its input".into(),
			));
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
		sources: input.sources(),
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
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
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				let proof = claimed
					.with_read(outside, async |lease| {
						let mut learn_run = Query::select();
						learn_run
							.column(ColumnRef::Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("id").eq(Expr::value(*run)));
						let keys = vec![LockKey::Uuid(*run)];
						let behavior =
							lock_order::late(lease.tx(), LockResource::TaskExecutions, &keys);
						let record: aidash_domain::Run = lock_order::queries::query_one_record(
							lease.tx().as_mut(),
							LockResource::TaskExecutions,
							keys,
							LockMode::Share,
							behavior,
							learn_run,
						)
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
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
						let source_unit = units::require(lease, *source_id, false).await?;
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				let (target_unit, current) = claimed
					.with_read(outside, async |lease| {
						let mut unit_ids = std::collections::BTreeSet::from([*target]);
						for source in sources {
							let Evidence::Unit { id, .. } = source else {
								return Err(Error::Invalid("recurring question source".into()));
							};
							unit_ids.insert(*id);
						}
						let mut loaded_units = std::collections::BTreeMap::new();
						for unit_id in unit_ids {
							let unit = units::require(lease, unit_id, false).await?;
							loaded_units.insert(unit_id, unit);
						}
						let target_unit = loaded_units.remove(target).ok_or(
							Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
						)?;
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
							let unit = loaded_units.get(id).ok_or(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							))?;
							if unit.bank != *bank || unit.revision != *revision {
								return Err(Error::Conflict("question source changed".into()));
							}
							current.push(unit.clone());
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
		.with_phase(outside, true, async |lease| {
			claimed.confirm(lease).await?;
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
