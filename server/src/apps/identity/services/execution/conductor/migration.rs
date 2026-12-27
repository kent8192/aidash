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

struct ValidatedMigration {
	plan: Plan,
	reorganization: String,
	sources: Vec<PieceRef>,
	holders: BTreeSet<String>,
}

fn holder_idle(source: &Run) -> bool {
	source.control == RunControl::Active
		&& source.lease_owner.is_none()
		&& (matches!(
			&source.state,
			RunState::Waiting(w)
				if matches!(
					**w,
					WaitingState::TaskWait { .. }
						| WaitingState::Human { .. }
						| WaitingState::Timer { .. }
				)
		) || matches!(source.state, RunState::Completed(_) | RunState::Failed(_)))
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
			if !holder_idle(&source) {
				return Err(Error::ToolRefused(
					MigrationRefusal::HolderBusy {
						words: holder.clone(),
					}
					.refused(),
				));
			}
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
		if !holder_idle(&source) {
			return Err(Error::ToolRefused(
				MigrationRefusal::HolderBusy {
					words: holder.clone(),
				}
				.refused(),
			));
		}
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
