//! Admission and handoff under the Root Task transaction. The journal owns
//! piece identity. Neither a model-supplied revision nor a tool retry grants access.
#[path = "migration/nodes.rs"]
pub(crate) mod nodes;
use super::*;
use crate::apps::{
	execution::models::{HumanRequest, RunInput},
	workspaces::repositories::topology_requests,
};
use aidash_domain::coordination::migration::MigrationRefusal;
use aidash_domain::{
	RunControl, RunState, WaitingState,
	intervention::Kind as InterventionKind,
	run_state::contracts::{
		HandoffBlock, HandoffContext, HandoffReadiness, derive_handoff_readiness,
	},
	topology::migration::{Mode, PieceRef, Plan, Record},
};
use std::collections::BTreeSet;

fn parse(input: &Value) -> Result<Option<Plan>> {
	let value = &input["migration"];
	if value.is_null() {
		return Ok(None);
	}
	if serde_json::to_vec(value)?.len() > topology::MAX_DOCUMENT_BYTES {
		return Err(Error::ToolRefused(MigrationRefusal::TooLarge.refused()));
	}
	serde_json::from_value(value.clone())
		.map(Some)
		.map_err(|e| {
			Error::ToolRefused(
				MigrationRefusal::Unreadable {
					words: e.to_string(),
				}
				.refused(),
			)
		})
}

fn signature(input: &Value) -> String {
	crate::registry::digest(input)
}

/// Resolve an idempotent retry before the ordinary stale revision check.
pub(super) fn replay(saved: &Saved, input: &Value) -> Result<Option<Value>> {
	let Some(id) = input["migration"]["id"].as_str() else {
		return Ok(None);
	};
	let Some(prior) = saved.state.migrations.get(id) else {
		return Ok(None);
	};
	if prior.signature != signature(input) {
		return Err(Error::Conflict(
			"That migration id already identifies a different submission.".into(),
		));
	}
	Ok(Some(outcome(prior)))
}

fn outcome(record: &Record) -> Value {
	json!({"revision":record.from_revision+1,"violations":[],"migration_id":record.plan.id})
}

pub(super) fn queue_violation(saved: &Saved, doc: &Topology) -> Option<Violation> {
	work_queues::check_queue_update(doc, &saved.runtime)
		.err()
		.map(|error| {
			Violation::new(
				Rule::Form,
				"migration",
				"/load_balancing",
				error.to_string(),
			)
		})
}

pub(super) fn preview(
	saved: Option<&Saved>,
	input: &Value,
	doc: &Topology,
	mut violations: Vec<Violation>,
) -> Value {
	let pieces = saved.map(|s| s.runtime.work.pieces()).unwrap_or_default();
	let mut resolved = None;
	if violations.is_empty()
		&& let Some(old) = saved
		&& let Some(violation) = queue_violation(old, doc)
	{
		violations.push(violation);
	}
	if !input["migration"].is_null() && violations.is_empty() {
		let check = (|| -> Result<()> {
			let current = saved
				.ok_or_else(|| Error::ToolRefused(MigrationRefusal::WithoutTopology.refused()))?;
			let mut work = current.runtime.work.clone();
			let plan = parse(input)?
				.ok_or_else(|| {
					Error::Internal("a migration that is present parsed as absent".into())
				})?
				.resolve(&pieces)
				.map_err(|words| {
					Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused())
				})?;
			work.migrate(doc, &plan).map_err(|words| {
				Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused())
			})?;
			resolved = Some(plan);
			Ok(())
		})();
		if let Err(e) = check {
			violations.push(Violation::new(
				Rule::Form,
				"migration",
				"/migration",
				e.to_string(),
			));
		}
	}
	let mut result = json!({"violations":violations});
	if let Some(old) = saved {
		result["revision"] = json!(old.revision);
		result["work_pieces"] = json!(pieces);
	}
	if let Some(plan) = resolved {
		result["migration"] = json!(plan);
	}
	result
}

#[derive(Default)]
pub(super) struct Handoff {
	pub record: Option<Record>,
	pub notices: Vec<topology::team::Notice>,
	sources: BTreeMap<String, Run>,
}

impl Handoff {
	pub fn summary(&self) -> Option<Value> {
		let r = self.record.as_ref()?;
		let mappings: Vec<_> = r
			.plan
			.mappings
			.iter()
			.map(|m| {
				let targets: Vec<_> = m
					.destinations
					.iter()
					.map(|d| json!({"holder":d.holder}))
					.collect();
				json!({"sources":m.sources, "destinations":targets})
			})
			.collect();
		Some(
			json!({"id":r.plan.id,"reason":r.plan.reason,"from_revision":r.from_revision,
            "to_revision":r.from_revision+1,"status":"completed","mappings":mappings}),
		)
	}

	pub fn result(&self, revision: i64) -> Value {
		self.record
			.as_ref()
			.map(outcome)
			.unwrap_or_else(|| json!({"revision":revision,"violations":[]}))
	}

	/// Validate both the Conductor's and each outgoing holder's read history
	/// using the *receiving* Run's admitted chain before publishing any notice.
	pub async fn authorize(
		&self,
		access: &mut Access,
		conductor: &Run,
		runtime: &teams::Runtime,
		previous: &BTreeMap<String, Uuid>,
		fresh: bool,
	) -> Result<()> {
		let Some(record) = &self.record else {
			return Ok(());
		};
		let mut layers: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
		let mut routes: BTreeMap<String, BTreeSet<Uuid>> = BTreeMap::new();
		for mapping in &record.plan.mappings {
			for destination in &mapping.destinations {
				let target = runtime.members.get(&destination.holder).ok_or_else(|| {
					Error::Internal("a migration destination is not a team member".into())
				})?;
				let receiver = target.run.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
				let task = goals::task(&mut **access.tx, target.task, false).await?;
				let chain = recipient_subjects(access, receiver).await?;
				check_handoff_visibility(
					access,
					&conductor.metadata(),
					&target.agent,
					&task,
					chain.clone(),
					None,
				)
				.await?;
				for source in &record.sources {
					if !mapping.sources.contains(&source.id) {
						continue;
					}
					let old = self.sources.get(&source.holder).ok_or_else(|| {
						Error::Internal("a migration source has no recorded Run".into())
					})?;
					if old.id != receiver {
						check_handoff_visibility(
							access,
							&old.metadata(),
							&target.agent,
							&task,
							chain.clone(),
							None,
						)
						.await?;
						routes
							.entry(source.holder.clone())
							.or_default()
							.insert(receiver);
						if !fresh && !previous.contains_key(&destination.holder) {
							layers.entry(target.task).or_default().insert(old.task_id);
						}
					}
				}
			}
		}
		// New Tasks can read a single authorized source snapshot. A merge
		// keeps each source distinct instead of picking an arbitrary Layer.
		for (task, sources) in layers {
			if sources.len() == 1
				&& let Some(&source) = sources.first()
			{
				crate::apps::execution::repositories::task_pods::record_layer_source(
					access.tx.native_mut(),
					&access.identity.tenant,
					task,
					source,
				)
				.await?;
			}
		}
		for (holder, targets) in routes {
			let old = &self.sources[&holder];
			// Remaining work, not a retained seat, decides who answers: a
			// holder kept in the Topology after all its work moved must not
			// keep the pending human question for that work.
			if runtime.work.unfinished(&holder) {
				continue;
			}
			if let Some(&to) = targets.first() {
				if targets.len() > 1
					&& matches!(&old.state, RunState::Waiting(w) if matches!(**w, WaitingState::Human{..}))
				{
					return Err(Error::ToolRefused(
						MigrationRefusal::NoSingleSuccessor {
							words: holder.clone(),
						}
						.refused(),
					));
				}
				HumanRequest::transfer_questions(&mut **access.tx, old.id, to).await?;
			}
		}
		Ok(())
	}
}

/// Evaluates local-only Topology Migration readiness via PR 2's typed
/// `HandoffReadiness` contract (ADR 0227 §2, §6).
///
/// - System-caused pauses meeting lease, wait-state, and external-side-effect
///   fences may migrate locally.
/// - Human manual pauses, Safety Stops, and Budget stops remain refused.
/// - Finished `Completed` / `Failed` holders with no pending external operation
///   or tenant deletion remain eligible to hand off remaining work.
fn check_local_handoff_readiness(
	holder: &str,
	source: &Run,
	open_intervention: Option<InterventionKind>,
	tenant_deletion: Option<Uuid>,
	external_operation_pending: bool,
) -> Result<()> {
	let readiness = derive_handoff_readiness(
		&source.state,
		&source.recovery,
		source.control,
		source.control_source,
		tenant_deletion,
		source.lease_owner,
		open_intervention,
		HandoffContext {
			external_operation_pending,
			authority_allows: true,
			human_parent: false,
		},
	);
	match readiness {
		HandoffReadiness::Ready => {
			if source.control == RunControl::Active
				&& !matches!(
					&source.state,
					RunState::Waiting(w)
						if matches!(
							**w,
							WaitingState::TaskWait { .. }
								| WaitingState::Human { .. }
								| WaitingState::Timer { .. }
						)
				) {
				return Err(Error::ToolRefused(
					MigrationRefusal::HolderBusy {
						words: holder.to_owned(),
					}
					.refused(),
				));
			}
			Ok(())
		}
		HandoffReadiness::Blocked(HandoffBlock::Terminal)
			if tenant_deletion.is_none()
				&& source.lease_owner.is_none()
				&& !external_operation_pending
				&& matches!(source.state, RunState::Completed(_) | RunState::Failed(_)) =>
		{
			Ok(())
		}
		HandoffReadiness::Blocked(HandoffBlock::ProtectedStop(_)) => Err(Error::ToolRefused(
			MigrationRefusal::LocalStopOrBudget.refused(),
		)),
		HandoffReadiness::Blocked(_) => Err(Error::ToolRefused(
			MigrationRefusal::HolderBusy {
				words: holder.to_owned(),
			}
			.refused(),
		)),
	}
}

async fn has_pending_external_operation(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
) -> Result<bool> {
	use reinhardt::query::{
		Alias, BinOper, Cond, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, types::PgBinOper,
	};
	let proof = |field: &str| {
		Func::coalesce(vec![
			Expr::col("result")
				.binary(
					BinOper::PgOperator(PgBinOper::JsonGetByIndex),
					Expr::value(field),
				)
				.eq(Expr::value(serde_json::json!(true))),
			Expr::value(false).into(),
		])
	};
	let stopped = proof("termination_confirmed").and(proof("runner_acknowledged"));
	// orm-query-exception: checks JSON result proof fields alongside typed OperationState
	let found: Option<i32> = crate::database::native::query_scalar(
		&Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.cond_where(
				Cond::any()
					.add(
						Expr::col("state").is_in(
							[
								aidash_domain::capabilities::operations::OperationState::Prepared,
								aidash_domain::capabilities::operations::OperationState::Submitted,
								aidash_domain::capabilities::operations::OperationState::Running,
								aidash_domain::capabilities::operations::OperationState::Cancelling,
							]
							.map(aidash_domain::capabilities::operations::OperationState::as_str),
						),
					)
					.add(
						Expr::col("state")
							.eq(
								aidash_domain::capabilities::operations::OperationState::Uncertain
									.as_str(),
							)
							.and(stopped.not()),
					),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if found.is_some() {
		return Ok(true);
	}
	let calls =
		crate::apps::execution::models::Invocation::without_outcome(&mut *tx, &[run_id]).await?;
	for call in calls {
		if call.outcome == crate::apps::execution::models::LostOutcome::Uncertain
			&& HumanRequest::confirmed_outcome(&mut *tx, &call.key)
				.await?
				.is_none()
		{
			return Ok(true);
		}
	}
	Ok(false)
}

async fn read_tenant_deletion_marker(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
) -> Result<Option<Uuid>> {
	let raw: Option<Option<String>> = crate::database::native::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("pending->>'tenant_deletion'"))
			.from(reinhardt::query::Alias::new("task_executions"))
			.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run_id)))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(raw
		.flatten()
		.and_then(|value| Uuid::parse_str(value.trim()).ok()))
}

// Preflight reads a snapshot. Preparation checks the same conditions again
// while holding the source Run lock.
async fn check_holder(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	holder: &str,
	source: &Run,
) -> Result<()> {
	let open = crate::apps::execution::repositories::interventions::summaries(tx, &[source.id])
		.await?
		.remove(&source.id)
		.map(|summary| summary.kind);
	let deletion = read_tenant_deletion_marker(tx, source.id).await?;
	let pending = has_pending_external_operation(tx, source.id).await?;
	check_local_handoff_readiness(holder, source, open, deletion, pending)
}

struct ValidatedMigration {
	plan: Plan,
	reorganization: String,
	sources: Vec<PieceRef>,
	holders: BTreeSet<String>,
}

/// Shared read-only migration plan parsing, approval, resolution, and
/// evidence-reuse validation used by both [`preflight_replacement`] and
/// [`prepare`].
async fn validate_plan(
	access: &mut Access,
	run: &Run,
	saved: &Saved,
	doc: &Topology,
	input: &Value,
	key: &str,
) -> Result<Option<ValidatedMigration>> {
	let explicit = parse(input)?;
	let changed = serde_json::to_value(doc)? != serde_json::to_value(&saved.document)?;
	if !changed && explicit.is_none() && input["from"] != "fresh" {
		return Ok(None);
	}
	let mode = topology_requests::migration_mode(access, run.thread_id).await?;
	topology_requests::require_proposed_mappings(access, &run.metadata(), input).await?;
	let plan = explicit.unwrap_or_else(|| Plan {
		id: format!("host-{}", crate::registry::digest(&json!([run.id, key]))),
		reason: topology::team::changed_whys(Some(&saved.document), doc)
			.into_values()
			.next()
			.unwrap_or_else(|| "Keep the existing assignments.".into()),
		evidence: format!(
			"Topology Request {} at revision {}",
			input["request"], saved.revision
		),
		mappings: Vec::new(),
	});
	let approval = plan.requires_approval(mode);
	if approval && !topology_requests::migration_approved(access, &run.metadata(), input).await? {
		let reason = if mode == Mode::Fixed {
			"The requester fixed the Topology."
		} else {
			"This change requires approval."
		};
		return Err(Error::ToolRefused(
			MigrationRefusal::NeedsConfirmation {
				words: reason.into(),
			}
			.refused(),
		));
	}
	if plan.mappings.iter().any(|m| m.select_holder.is_some()) {
		return Err(Error::ToolRefused(
			MigrationRefusal::SelectHolderUnresolved.refused(),
		));
	}
	let pieces = saved.runtime.work.pieces();
	let plan = plan
		.resolve(&pieces)
		.map_err(|words| Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused()))?;
	let reorganization = crate::registry::digest(&json!([doc, plan.mappings, plan.evidence]));
	if saved
		.state
		.migrations
		.values()
		.any(|r| r.reorganization == reorganization)
	{
		return Err(Error::ToolRefused(
			MigrationRefusal::EvidenceReused.refused(),
		));
	}
	let sources = plan.selected(&pieces);
	let holders: BTreeSet<String> = sources.iter().map(|p| p.holder.clone()).collect();
	Ok(Some(ValidatedMigration {
		plan,
		reorganization,
		sources,
		holders,
	}))
}

/// Read-only preflight matching `teams::conduct`'s `migration::prepare` +
/// `runtime.work.check_replacement(doc)` ordering: resolves and validates any
/// explicit migration plan, checks holder readiness read-only, projects
/// `Work::migrate` onto a cloned `Work`, and checks `check_replacement` on the
/// projected `Work` without writing or locking rows.
pub(super) async fn preflight_replacement(
	access: &mut Access,
	run: &Run,
	saved: &Saved,
	doc: &Topology,
	input: &Value,
	key: &str,
) -> Result<()> {
	let mut projected = saved.runtime.work.clone();
	if let Some(validated) = validate_plan(access, run, saved, doc, input, key).await? {
		for holder in &validated.holders {
			let member = saved.runtime.members.get(holder).ok_or_else(|| {
				Error::ToolRefused(
					MigrationRefusal::NoLocalHolder {
						words: holder.clone(),
					}
					.refused(),
				)
			})?;
			let id = member.run.ok_or_else(|| {
				Error::ToolRefused(
					MigrationRefusal::HolderNotStarted {
						words: holder.clone(),
					}
					.refused(),
				)
			})?;
			let source = RunInput::read_run(&mut **access.tx, id).await?;
			check_holder(&mut **access.tx, holder, &source).await?;
		}
		projected.migrate(doc, &validated.plan).map_err(|words| {
			Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused())
		})?;
	}
	projected
		.check_replacement(doc)
		.map_err(|reason| Error::Conflict(reason.into()))
}

pub(super) async fn prepare(
	access: &mut Access,
	run: &Run,
	saved: &mut Saved,
	doc: &Topology,
	input: &Value,
	key: &str,
) -> Result<Handoff> {
	let Some(ValidatedMigration {
		plan,
		reorganization,
		sources,
		holders,
	}) = validate_plan(access, run, saved, doc, input, key).await?
	else {
		return Ok(Handoff::default());
	};
	let mut runs = BTreeMap::new();
	for holder in holders {
		let member = saved.runtime.members.get(&holder).ok_or_else(|| {
			Error::ToolRefused(
				MigrationRefusal::NoLocalHolder {
					words: holder.clone(),
				}
				.refused(),
			)
		})?;
		let id = member.run.ok_or_else(|| {
			Error::ToolRefused(
				MigrationRefusal::HolderNotStarted {
					words: holder.clone(),
				}
				.refused(),
			)
		})?;
		// Holders come in name order and the Conductor's Run is held, so a
		// source can precede a held Run. A contended one starts over.
		let source = RunInput::late_run(&mut **access.tx, id).await?;
		// The row lock keeps a new worker from claiming the source before
		// either the decision commits or rollback releases the preparation.
		check_holder(&mut **access.tx, &holder, &source).await?;
		runs.insert(holder, source);
	}
	nodes::ensure_coordinated_in(access, run, saved, doc, input).await?;
	let record = Record {
		plan,
		signature: signature(input),
		reorganization,
		from_revision: saved.state.revision,
		sources,
	};
	let notices = saved
		.change(
			&mut **access.tx,
			topology::journal::Change::WorkMigrated {
				record: Box::new(record.clone()),
				document: Box::new(doc.clone()),
			},
			format!("migration:{}", record.plan.id),
		)
		.await?;
	Ok(Handoff {
		record: Some(record),
		notices,
		sources: runs,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		ControlSource, RecoveryState,
		run_state::{TerminalState, ThinkingState},
	};

	fn sample_run(
		state: RunState,
		control: RunControl,
		control_source: ControlSource,
		lease_owner: Option<Uuid>,
	) -> Run {
		Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			node: aidash_domain::nodes::NodeName::parse("brave-otter-k3m9q2xa").unwrap(),
			home_node: "aidash://home/brave-otter-k3m9q2xa".into(),
			agent_id: "worker".into(),
			agent_version: "1.0.0".into(),
			state_version: Default::default(),
			state,
			recovery: RecoveryState::default(),
			control,
			control_revision: 0,
			control_source,
			context: aidash_domain::context::Context::default(),
			step: 1,
			revision: 1,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			causes: Default::default(),
			lease_owner,
			updated_at: chrono::Utc::now(),
		}
	}

	#[test]
	fn local_migration_allows_safe_system_pause_and_refuses_protected_stops() {
		let paused_thinking = || RunState::Thinking(ThinkingState::default());
		for kind in [
			InterventionKind::ContextUnreducible,
			InterventionKind::RepeatPause,
			InterventionKind::AuthorityPause,
			InterventionKind::OutageExhausted,
			InterventionKind::ExternalAgentAllowance,
		] {
			let run = sample_run(
				paused_thinking(),
				RunControl::Paused,
				ControlSource::System,
				None,
			);
			assert!(
				check_local_handoff_readiness("a", &run, Some(kind), None, false).is_ok(),
				"expected system pause {kind:?} to migrate locally"
			);
		}

		// Lease, pending external op, tenant deletion, and unsupported waits block migration.
		let leased = sample_run(
			paused_thinking(),
			RunControl::Paused,
			ControlSource::System,
			Some(Uuid::new_v4()),
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&leased,
				Some(InterventionKind::ContextUnreducible),
				None,
				false
			)
			.is_err()
		);
		let clean_paused = sample_run(
			paused_thinking(),
			RunControl::Paused,
			ControlSource::System,
			None,
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&clean_paused,
				Some(InterventionKind::ContextUnreducible),
				None,
				true
			)
			.is_err()
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&clean_paused,
				Some(InterventionKind::ContextUnreducible),
				Some(Uuid::new_v4()),
				false
			)
			.is_err()
		);
		let op_wait = sample_run(
			RunState::Waiting(Box::new(WaitingState::Operation {
				operation_id: Uuid::new_v4(),
				wake_at: chrono::Utc::now(),
				resume: Default::default(),
			})),
			RunControl::Paused,
			ControlSource::System,
			None,
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&op_wait,
				Some(InterventionKind::ContextUnreducible),
				None,
				false
			)
			.is_err()
		);

		// Human manual pause, Safety Stop, Budget stop, and unknown system pause stay refused.
		let manual = sample_run(
			paused_thinking(),
			RunControl::Paused,
			ControlSource::Tenant,
			None,
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&manual,
				Some(InterventionKind::ManualPause),
				None,
				false
			)
			.is_err()
		);
		let safety = sample_run(
			paused_thinking(),
			RunControl::Paused,
			ControlSource::DeploymentAdministrator,
			None,
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&safety,
				Some(InterventionKind::SafetyStop),
				None,
				false
			)
			.is_err()
		);
		assert!(
			check_local_handoff_readiness(
				"a",
				&clean_paused,
				Some(InterventionKind::BudgetStop),
				None,
				false
			)
			.is_err()
		);
		assert!(check_local_handoff_readiness("a", &clean_paused, None, None, false).is_err());

		// Active safe waits and terminal Completed/Failed stay allowed; Cancelled/Thinking stay refused.
		let active_wait = sample_run(
			RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: chrono::Utc::now(),
				resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState::default()),
			})),
			RunControl::Active,
			ControlSource::System,
			None,
		);
		assert!(check_local_handoff_readiness("a", &active_wait, None, None, false).is_ok());
		let active_thinking = sample_run(
			paused_thinking(),
			RunControl::Active,
			ControlSource::System,
			None,
		);
		assert!(check_local_handoff_readiness("a", &active_thinking, None, None, false).is_err());
		let completed = sample_run(
			RunState::Completed(TerminalState {}),
			RunControl::Active,
			ControlSource::System,
			None,
		);
		assert!(check_local_handoff_readiness("a", &completed, None, None, false).is_ok());
		let cancelled = sample_run(
			RunState::Cancelled(TerminalState {}),
			RunControl::Cancelled,
			ControlSource::Tenant,
			None,
		);
		assert!(check_local_handoff_readiness("a", &cancelled, None, None, false).is_err());
	}
}
