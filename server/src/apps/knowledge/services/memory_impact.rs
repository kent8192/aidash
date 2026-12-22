//! Authorized impact inspection: which visible Runs and derived Units depend on
//! a Unit, before or after it changes (Issue #127).
use super::native_memory::{bank_provider, policy, scope};
use crate::apps::knowledge::repositories::{
	access::Lease, deletion_marks, memory_impact as repository, units,
};
use crate::{Error, Result, authorization::identity::Actor, store::Store};
use aidash_domain::memory::impact::{
	AffectedRun, DeletionImpact, DerivedUnit, Impact, ImpactQuery, Limits, RUN_SCAN_PER_UNIT,
	RUNS_PER_UNIT, UnitImpact, fenced,
};
use std::collections::{BTreeSet, VecDeque};
use uuid::Uuid;

pub async fn impact(store: &Store, actor: &Actor, input: ImpactQuery) -> Result<Impact> {
	let mut lease = Lease::begin(store, actor, input.bank.thread).await?;
	let result = async {
		scope(store, &mut lease, &input.bank, "memory.read").await?;
		bank_provider(&mut lease, &input.bank, &input.provider).await?;
		let policy = policy(&mut lease, &input.bank.tenant, &input.provider).await?;
		let builtin = crate::apps::knowledge::repositories::bank_settings::is_builtin(
			&mut lease,
			&input.bank,
		)
		.await?;
		input.validate(&policy.bounds)?;
		let limits = Limits {
			runs_per_unit: RUNS_PER_UNIT,
			run_scan_per_unit: RUN_SCAN_PER_UNIT,
			derived_visits: policy.bounds.max_graph_visits,
		};
		let mut complete = true;
		let mut units = Vec::with_capacity(input.units.len());
		for id in &input.units {
			// A Unit of another Bank answers exactly like an unknown ID, so the
			// view cannot probe identities outside the authorized Bank.
			let Some(unit) = units::load(&mut lease, *id, false)
				.await?
				.filter(|unit| unit.bank == input.bank)
			else {
				units.push(UnitImpact {
					id: *id,
					readable_revision: None,
					runs: vec![],
					derived: vec![],
					person_deletion: None,
				});
				continue;
			};
			// Retention and lost support fence a read before the maintenance sweep
			// marks the Unit stale, exactly as the Run recheck does at its next
			// boundary.
			let readable_revision = if unit.visible() && supported(&mut lease, &unit).await? {
				Some(unit.revision)
			} else {
				None
			};
			let (runs, runs_complete) =
				runs(store, &mut lease, *id, readable_revision, limits, builtin).await?;
			let (derived, derived_complete) =
				derived(store, &mut lease, *id, limits.derived_visits).await?;
			complete &= runs_complete && derived_complete;
			let person_deletion = if !unit.deleted && builtin {
				match deletion_preview(store, &mut lease, *id, limits.derived_visits).await {
					Ok(impact) => Some(impact),
					Err(Error::Conflict(_)) => {
						complete = false;
						None
					}
					Err(error) => return Err(error),
				}
			} else {
				None
			};
			units.push(UnitImpact {
				id: *id,
				readable_revision,
				runs,
				derived,
				person_deletion,
			});
		}
		Ok(Impact {
			units,
			complete,
			limits,
			observed_at: chrono::Utc::now(),
		})
	}
	.await;
	lease.finish(result).await
}

async fn deletion_preview(
	store: &Store,
	lease: &mut Lease<'_>,
	root: Uuid,
	cap: usize,
) -> Result<DeletionImpact> {
	let impact = deletion_marks::impact(lease, root, cap).await?;
	let mut facts_to_mark = 0;
	for id in impact.facts {
		if let Some(unit) = units::load(lease, id, false).await?
			&& unit.visible()
			&& readable(store, lease, &unit).await?
		{
			facts_to_mark += 1;
		}
	}
	let mut runs_to_notify = 0;
	for id in impact.readers.keys() {
		if let Some(run) = repository::run(lease, *id).await?
			&& !run.phase.is_terminal()
			&& run.control != aidash_domain::RunControl::Cancelled
			&& visible(lease, &run).await?
		{
			runs_to_notify += 1;
		}
	}
	for grant in impact.remote_readers.keys() {
		if let Some(thread) = deletion_marks::active_remote_thread(lease, *grant).await? {
			let Some(access) = lease.access() else {
				continue;
			};
			let resource = match access.thread(thread).await {
				Ok(resource) => resource,
				Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::NotFound(_)) => continue,
				Err(error) => return Err(error),
			};
			match access.require(&resource, "thread.read").await {
				Ok(()) => runs_to_notify += 1,
				Err(Error::Forbidden | Error::ForbiddenBecause(_)) => {}
				Err(error) => return Err(error),
			}
		}
	}
	Ok(DeletionImpact {
		facts_to_mark,
		runs_to_notify,
	})
}

/// Visible Runs that read `unit`. Hidden Runs are skipped without a trace.
async fn runs(
	store: &Store,
	lease: &mut Lease<'_>,
	unit: Uuid,
	readable_revision: Option<i64>,
	limits: Limits,
	builtin: bool,
) -> Result<(Vec<AffectedRun>, bool)> {
	let mut reads = repository::run_reads(lease, unit, limits.run_scan_per_unit).await?;
	let mut complete = reads.len() <= limits.run_scan_per_unit;
	reads.truncate(limits.run_scan_per_unit);
	let mut runs = Vec::new();
	for (id, read_revision) in reads {
		let Some(run) = repository::run(lease, id).await? else {
			continue;
		};
		if !run.is_local(store.deployment.as_str()) || !visible(lease, &run).await? {
			continue;
		}
		if runs.len() == limits.runs_per_unit {
			complete = false;
			break;
		}
		runs.push(AffectedRun {
			id,
			task_id: run.task_id,
			phase: run.phase,
			control: run.control,
			read_revision,
			fenced: !builtin && fenced(read_revision, readable_revision),
		});
	}
	Ok((runs, complete))
}

/// A Run is listed only if its base disclosure holds for the requester; its
/// read journal may already be fenced, which is what the view reports.
async fn visible(lease: &mut Lease<'_>, run: &aidash_domain::RunMetadata) -> Result<bool> {
	match lease.access() {
		Some(access) => access.run_base_visible(run).await,
		None => Ok(true),
	}
}

/// Live derived Units reachable from `root`, breadth first within the pinned
/// visit bound. Traversal continues through Units the requester cannot see,
/// but only visible ones are reported.
async fn derived(
	store: &Store,
	lease: &mut Lease<'_>,
	root: Uuid,
	cap: usize,
) -> Result<(Vec<DerivedUnit>, bool)> {
	let mut pending = VecDeque::from([root]);
	let mut seen = BTreeSet::from([root]);
	let mut derived = Vec::new();
	while let Some(source) = pending.pop_front() {
		for id in repository::dependents(lease, source, cap).await? {
			if !seen.insert(id) {
				continue;
			}
			if seen.len() > cap + 1 {
				return Ok((derived, false));
			}
			pending.push_back(id);
			let Some(unit) = units::load(lease, id, false).await? else {
				continue;
			};
			if !unit.visible() || !live(store, lease, &unit).await? {
				continue;
			}
			derived.push(DerivedUnit {
				id: unit.id,
				bank: unit.bank,
				revision: unit.revision,
				kind: unit.content.kind,
			});
		}
	}
	Ok((derived, true))
}

async fn readable(
	store: &Store,
	lease: &mut Lease<'_>,
	unit: &aidash_domain::memory::Unit,
) -> Result<bool> {
	match scope(store, lease, &unit.bank, "memory.read").await {
		Ok(()) => Ok(true),
		Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

/// Whether `unit` passes the same checks as an ordinary memory listing:
/// requester authority, retention, and current support.
async fn live(
	store: &Store,
	lease: &mut Lease<'_>,
	unit: &aidash_domain::memory::Unit,
) -> Result<bool> {
	Ok(readable(store, lease, unit).await? && supported(lease, unit).await?)
}

/// Whether `unit` is within retention and every Unit it rests on is current,
/// as the Run read recheck requires.
async fn supported(lease: &mut Lease<'_>, unit: &aidash_domain::memory::Unit) -> Result<bool> {
	let Some(policy) = unexpired(lease, unit).await? else {
		return Ok(false);
	};
	match units::current(
		lease,
		unit.bank.thread,
		&unit.content.evidence,
		policy.bounds.max_graph_visits,
	)
	.await
	{
		Ok(()) => Ok(true),
		Err(Error::Conflict(_) | Error::Forbidden | Error::ForbiddenBecause(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

/// The Bank policy while `unit` is within retention; `None` once expired.
async fn unexpired(
	lease: &mut Lease<'_>,
	unit: &aidash_domain::memory::Unit,
) -> Result<Option<aidash_domain::memory::Policy>> {
	match units::unexpired(lease, unit).await {
		Ok(policy) => Ok(Some(policy)),
		Err(Error::Conflict(_) | Error::Forbidden | Error::ForbiddenBecause(_)) => Ok(None),
		Err(error) => Err(error),
	}
}
