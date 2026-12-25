//! Inspection discloses persisted diagnostics only after the current Run visibility decision.
use crate::{
	Error, OutsideTx, Result,
	ports::authorization::run_details::{
		InspectionPage, RunDetails, RunDetailsRepository, RunDetailsScope,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{RunInspection, context::lifecycle::JournalState};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use uuid::Uuid;
pub async fn inspect(
	repository: &dyn RunDetailsRepository,
	outside: &mut OutsideTx,
	id: Uuid,
	page: InspectionPage,
) -> Result<RunDetails> {
	let slot = Arc::new(Mutex::new(None::<RunDetails>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, _within| {
				Box::pin(async move {
					let details = inspect_in(scope, id, page).await?;
					*slot_for_work.lock().expect("run details slot") = Some(details);
					Ok(())
				})
			}),
		)
		.await?;
	let details = slot.lock().expect("run details slot").take();
	let mut details =
		details.ok_or_else(|| Error::Internal("run details scope lost its result".into()))?;
	// Media input routes depend on the executable Binding snapshot. They are
	// read in transactions of their own, after the scope above has ended.
	if details.run.context.is_some() {
		details.media_input_routes = repository
			.media_input_routes(outside, &details.run.metadata)
			.await?;
	}
	Ok(details)
}
/// The same visibility decision as [`inspect`], without reading the Run's
/// persisted diagnostics. A missing or invisible Run is `Forbidden`.
pub async fn visible(
	repository: &dyn RunDetailsRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<RunInspection> {
	let slot = Arc::new(Mutex::new(None::<RunInspection>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, _within| {
				Box::pin(async move {
					let run = visible_in(scope, id).await?;
					*slot_for_work.lock().expect("run visibility slot") = Some(run);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("run visibility slot")
		.take()
		.ok_or_else(|| Error::Internal("run visibility scope lost its run".into()))
}
pub async fn visible_in(scope: &mut dyn RunDetailsScope, id: Uuid) -> Result<RunInspection> {
	let run = in_thread(scope, id).await?;
	scope.prepare_visible(std::slice::from_ref(&run)).await?;
	if !scope.run_visible(&run).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	Ok(run)
}
/// [`visible_in`] for many Runs, each `None` where [`visible_in`] is `Forbidden`.
///
/// The Runs are read together, and each Thread's Runs are prepared together
/// under that Thread's authority, so the reads do not grow with the Runs of
/// one Thread. Runs of another Node keep the caller's authority and are
/// decided first, before any Thread context is set; the caller restores its
/// own context afterwards.
pub async fn visible_many_in(
	scope: &mut dyn RunDetailsScope,
	ids: &[Uuid],
) -> Result<HashMap<Uuid, Option<RunInspection>>> {
	visible_many_counted_in(scope, ids)
		.await
		.map(|(visible, _)| visible)
}
/// [`visible_many_in`], and the Node each hidden Run's check gave up on
/// because it did not answer, for a list to count (#770).
pub async fn visible_many_counted_in(
	scope: &mut dyn RunDetailsScope,
	ids: &[Uuid],
) -> Result<(HashMap<Uuid, Option<RunInspection>>, HashMap<Uuid, String>)> {
	let mut silent = HashMap::new();
	let mut visible: HashMap<_, _> = ids.iter().map(|id| (*id, None)).collect();
	let mut remote = Vec::new();
	let mut local = BTreeMap::<Uuid, Vec<RunInspection>>::new();
	for raw in scope.runs(ids).await? {
		if !visible.contains_key(&raw.metadata.id) {
			continue;
		}
		let run = raw.inspect();
		if run.is_local(scope.node_id()) {
			local.entry(run.thread_id).or_default().push(run);
		} else {
			remote.push(run);
		}
	}
	decide_prepared(scope, remote, &mut visible, &mut silent).await?;
	for (thread_id, runs) in local {
		let thread = match scope.thread(thread_id).await {
			Ok(thread) => thread,
			Err(Error::ForbiddenBecause(_)) => continue,
			Err(error) => return Err(error),
		};
		scope.set_context(thread.attributes.clone());
		match scope.require(&thread, "thread.read").await {
			Ok(()) => {}
			Err(Error::ForbiddenBecause(_)) => continue,
			Err(error) => return Err(error),
		}
		decide_prepared(scope, runs, &mut visible, &mut silent).await?;
	}
	Ok((visible, silent))
}
/// Prepare `runs` under the current authority and decide each one.
async fn decide_prepared(
	scope: &mut dyn RunDetailsScope,
	runs: Vec<RunInspection>,
	visible: &mut HashMap<Uuid, Option<RunInspection>>,
	silent: &mut HashMap<Uuid, String>,
) -> Result<()> {
	if runs.is_empty() {
		return Ok(());
	}
	match scope.prepare_visible(&runs).await {
		Ok(()) => {}
		// The batch read refused as a whole: decide each Run on its own.
		Err(Error::ForbiddenBecause(_)) => {
			for run in runs {
				let id = run.id;
				match scope.prepare_visible(std::slice::from_ref(&run)).await {
					Ok(()) => {}
					Err(Error::ForbiddenBecause(_)) => continue,
					Err(error) => return Err(error),
				}
				if decide(scope, &run, silent).await? {
					visible.insert(id, Some(run));
				}
			}
			return Ok(());
		}
		Err(error) => return Err(error),
	}
	for run in runs {
		if decide(scope, &run, silent).await? {
			visible.insert(run.id, Some(run));
		}
	}
	Ok(())
}
async fn decide(
	scope: &mut dyn RunDetailsScope,
	run: &RunInspection,
	silent: &mut HashMap<Uuid, String>,
) -> Result<bool> {
	scope.begin_run_check();
	let visible = match scope.run_visible(run).await {
		Ok(visible) => visible,
		Err(Error::ForbiddenBecause(_)) => false,
		Err(error) => return Err(error),
	};
	if let (false, Some(node)) = (visible, scope.take_run_silence()) {
		silent.insert(run.id, node);
	}
	Ok(visible)
}
async fn in_thread(scope: &mut dyn RunDetailsScope, id: Uuid) -> Result<RunInspection> {
	let raw = scope
		.run(id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let run = raw.inspect();
	if run.is_local(scope.node_id()) {
		let thread = scope.thread(run.thread_id).await?;
		scope.set_context(thread.attributes.clone());
		scope.require(&thread, "thread.read").await?;
	}
	Ok(run)
}
async fn inspect_in(
	scope: &mut dyn RunDetailsScope,
	id: Uuid,
	page: InspectionPage,
) -> Result<RunDetails> {
	let mut run = in_thread(scope, id).await?;
	if !scope.run_visible(&run).await? {
		return Err(scope.run_reads_block(&run).await?.map_or(
			Error::ForbiddenBecause(ForbiddenReason::NotVisible),
			Error::RunHidden,
		));
	}
	// Offered only to a local caller who may decline it, decided without recording a denial.
	let offered = run.declinable_call.take();
	let declinable_call = match offered {
		Some(offered)
			if run.control == aidash_domain::RunControl::Paused
				&& run.is_local(scope.node_id())
				&& scope.may_decline(&run).await? =>
		{
			Some(offered)
		}
		_ => None,
	};
	let offset = page.offset;
	let journal_state = scope.journal_state(id).await?;
	let erased = journal_state == Some(JournalState::Erased);
	if erased {
		// The erasure still redacts these copies after its read fence.
		run.context = None;
		run.state = None;
		run.state_error = None;
		run.recovery = None;
		run.metadata.causes.erase();
	}
	let invocations = if erased {
		vec![]
	} else {
		scope.invocations(id, offset).await?
	};
	let provider_tool_activity = if journal_state.is_some() {
		vec![]
	} else {
		scope.provider_tool_activity(id, offset).await?
	};
	let memory = scope.memory(&run.metadata).await?;
	let (intervention, intervention_detail) = scope
		.intervention(id, run.is_local(scope.node_id()))
		.await?
		.map_or((None, None), |(summary, detail)| {
			(Some(summary), detail.filter(|_| !erased))
		});
	Ok(RunDetails {
		intervention,
		intervention_detail,
		memory_notice_received: scope.memory_notice_received(id).await?,
		journal_state,
		provider_tool_activity,
		egress_requests: scope.egress_requests(id, offset).await?,
		egress_waits: scope.egress_waits(&run.metadata, offset).await?,
		stints: scope.stints(id, &page).await?,
		run,
		declinable_call,
		invocations,
		memory,
		media_input_routes: vec![],
	})
}
#[cfg(test)]
mod tests;
